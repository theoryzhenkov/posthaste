use super::*;

/// Reads a text column as a closed id. An empty value is not a valid id, so the
/// row is corrupt: the failure rides rusqlite's conversion error and
/// [`sql_to_store_error`] classifies it as `StoreError::Corruption`.
pub(crate) fn id_column<T>(row: &Row<'_>, index: usize) -> rusqlite::Result<T>
where
    T: TryFrom<String, Error = EmptyId>,
{
    let raw: String = row.get(index)?;
    T::try_from(raw).map_err(|error| empty_id_error(index, error))
}

/// Like [`id_column`] for a nullable column.
pub(crate) fn optional_id_column<T>(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<T>>
where
    T: TryFrom<String, Error = EmptyId>,
{
    row.get::<_, Option<String>>(index)?
        .map(|raw| T::try_from(raw).map_err(|error| empty_id_error(index, error)))
        .transpose()
}

/// Reads a text column as a [`Keyword`]. A stored value that is not a valid
/// keyword is a corrupt row, classified like [`id_column`].
pub(crate) fn keyword_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Keyword> {
    let raw: String = row.get(index)?;
    Keyword::new(raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// Reads a text column as a [`Timestamp`]. The store writes only the canonical
/// form so a value that does
/// not parse is a corrupt row, classified like [`id_column`].
pub(crate) fn timestamp_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Timestamp> {
    let raw: String = row.get(index)?;
    parse_timestamp(index, &raw)
}

/// Like [`timestamp_column`] for a nullable column.
pub(crate) fn optional_timestamp_column(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<Timestamp>> {
    row.get::<_, Option<String>>(index)?
        .map(|raw| parse_timestamp(index, &raw))
        .transpose()
}

/// Parses a stored timestamp read outside a row closure (a column fetched as
/// text and decoded later). Same classification as [`timestamp_column`].
pub(crate) fn stored_timestamp(raw: &str) -> Result<Timestamp, StoreError> {
    raw.parse()
        .map_err(|error: InvalidTimestamp| StoreError::Corruption(error.to_string()))
}

fn parse_timestamp(index: usize, raw: &str) -> rusqlite::Result<Timestamp> {
    raw.parse().map_err(|error: InvalidTimestamp| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// A stored mailbox role outside the [`MailboxRole`] vocabulary.
#[derive(Debug)]
pub(crate) struct InvalidRole(pub(crate) String);

impl std::fmt::Display for InvalidRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown mailbox role {:?}", self.0)
    }
}

impl std::error::Error for InvalidRole {}

/// Reads a nullable role column. The store writes only typed [`MailboxRole`]
/// values, so a role string outside the vocabulary is a corrupt row, classified
/// like [`id_column`].
pub(crate) fn role_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<MailboxRole>> {
    row.get::<_, Option<String>>(index)?
        .map(|raw| {
            MailboxRole::parse(&raw).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(InvalidRole(raw)),
                )
            })
        })
        .transpose()
}

/// The rusqlite error an empty id in column `index` is reported as.
pub(crate) fn empty_id_error(index: usize, error: EmptyId) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_id_column_is_reported_as_store_corruption() {
        let connection = Connection::open_in_memory().expect("open");

        let error = connection
            .query_row("SELECT ''", [], |row| id_column::<MessageId>(row, 0))
            .map_err(sql_to_store_error)
            .unwrap_err();

        assert!(matches!(error, StoreError::Corruption(_)), "{error:?}");
    }

    #[test]
    fn an_invalid_keyword_column_is_reported_as_store_corruption() {
        let connection = Connection::open_in_memory().expect("open");

        let error = connection
            .query_row("SELECT 'has space'", [], |row| keyword_column(row, 0))
            .map_err(sql_to_store_error)
            .unwrap_err();

        assert!(matches!(error, StoreError::Corruption(_)), "{error:?}");
    }

    #[test]
    fn a_role_column_reads_known_roles_and_null_as_none() {
        let connection = Connection::open_in_memory().expect("open");

        let (known, absent) = connection
            .query_row("SELECT 'inbox', NULL", [], |row| {
                Ok((role_column(row, 0)?, role_column(row, 1)?))
            })
            .expect("decode");

        assert_eq!(known, Some(MailboxRole::Inbox));
        assert_eq!(absent, None);
    }

    #[test]
    fn an_unknown_role_column_is_reported_as_store_corruption() {
        let connection = Connection::open_in_memory().expect("open");

        let error = connection
            .query_row("SELECT 'important'", [], |row| role_column(row, 0))
            .map_err(sql_to_store_error)
            .unwrap_err();

        assert!(matches!(error, StoreError::Corruption(_)), "{error:?}");
    }

    #[test]
    fn a_stored_keyword_column_is_canonicalized() {
        let connection = Connection::open_in_memory().expect("open");

        let keyword = connection
            .query_row("SELECT '$Seen'", [], |row| keyword_column(row, 0))
            .expect("decode");

        assert_eq!(keyword, Keyword::SEEN);
    }

    #[test]
    fn a_non_empty_id_column_decodes_and_null_is_none() {
        let connection = Connection::open_in_memory().expect("open");

        let (id, absent) = connection
            .query_row("SELECT 'm1', NULL", [], |row| {
                Ok((
                    id_column::<MessageId>(row, 0)?,
                    optional_id_column::<MessageId>(row, 1)?,
                ))
            })
            .expect("decode");

        assert_eq!(id.as_str(), "m1");
        assert_eq!(absent, None);
    }
}
