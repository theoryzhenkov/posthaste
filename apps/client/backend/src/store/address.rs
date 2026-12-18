//! Display addresses. Base stores an address the way the adapters format it,
//! `Name <email>` or a bare `email`; this is the one parser back to its parts,
//! used for row conversion in Rust and, as the `addr_name` and `addr_email`
//! SQL scalars, for filtering and sorting.

use posthaste_domain_model::Recipient;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::Connection;

/// Splits a display address into its name and email. `None` for a blank
/// string. A string without angle brackets is taken as the email.
pub(super) fn parse_address(raw: &str) -> Option<Recipient> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if open < close {
            let name = trimmed[..open].trim().trim_matches('"').trim();
            return Some(Recipient {
                name: (!name.is_empty()).then(|| name.to_string()),
                email: trimmed[open + 1..close].trim().to_string(),
            });
        }
    }
    Some(Recipient {
        name: None,
        email: trimmed.to_string(),
    })
}

/// Parses a JSON array of display addresses, as base stores recipient lists.
pub(super) fn parse_address_list(json: &str) -> Result<Vec<Recipient>, serde_json::Error> {
    let raw: Vec<String> = serde_json::from_str(json)?;
    Ok(raw
        .iter()
        .filter_map(|entry| parse_address(entry))
        .collect())
}

/// Registers `addr_name(text)` and `addr_email(text)`. Both return NULL for a
/// NULL or blank argument; `addr_name` also for an address without a name.
pub(super) fn register(connection: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function("addr_name", 1, flags, |ctx| {
        Ok(parsed_argument(ctx)?.and_then(|address| address.name))
    })?;
    connection.create_scalar_function("addr_email", 1, flags, |ctx| {
        Ok(parsed_argument(ctx)?.map(|address| address.email))
    })
}

fn parsed_argument(ctx: &Context<'_>) -> rusqlite::Result<Option<Recipient>> {
    Ok(ctx.get_raw(0).as_str_or_null()?.and_then(parse_address))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(raw: &str) -> Option<(Option<String>, String)> {
        parse_address(raw).map(|address| (address.name, address.email))
    }

    #[test]
    fn splits_name_and_email() {
        assert_eq!(
            parts("Ada Lovelace <ada@example.com>"),
            Some((Some("Ada Lovelace".into()), "ada@example.com".into()))
        );
        assert_eq!(
            parts("\"Lovelace, Ada\" < ada@example.com >"),
            Some((Some("Lovelace, Ada".into()), "ada@example.com".into()))
        );
    }

    #[test]
    fn a_bare_string_is_the_email() {
        assert_eq!(
            parts(" ada@example.com "),
            Some((None, "ada@example.com".into()))
        );
        assert_eq!(
            parts("<ada@example.com>"),
            Some((None, "ada@example.com".into()))
        );
        // The adapters emit the name alone when an address has no email.
        assert_eq!(parts("Undisclosed"), Some((None, "Undisclosed".into())));
    }

    #[test]
    fn blank_is_no_address() {
        assert_eq!(parts(""), None);
        assert_eq!(parts("   "), None);
    }

    #[test]
    fn a_name_containing_brackets_uses_the_last_pair() {
        assert_eq!(
            parts("Ada <the first> <ada@example.com>"),
            Some((Some("Ada <the first>".into()), "ada@example.com".into()))
        );
    }

    #[test]
    fn a_list_skips_blank_entries() {
        let parsed = parse_address_list(r#"["A <a@x>", " ", "b@x"]"#).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].email, "b@x");
        assert!(parse_address_list("not json").is_err());
    }
}
