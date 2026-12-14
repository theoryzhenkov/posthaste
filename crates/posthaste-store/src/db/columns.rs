use super::*;

pub(super) fn ensure_column(
    connection: &Connection,
    table_name: &str,
    column_name: &str,
    // Borrowed rather than `&'static`: a caller adding the same column to both
    // message planes builds the statement with `format!`.
    alter_sql: &str,
) -> Result<(), StoreError> {
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table_name})"))
        .map_err(sql_to_store_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sql_to_store_error)?;
    for column in columns {
        if column.map_err(sql_to_store_error)? == column_name {
            return Ok(());
        }
    }
    connection
        .execute(alter_sql, [])
        .map_err(sql_to_store_error)?;
    Ok(())
}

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
