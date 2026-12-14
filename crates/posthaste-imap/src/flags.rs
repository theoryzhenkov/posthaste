//! The one mapping between IMAP flags and domain keywords, both directions.
//!
//! - System flags `\Seen`, `\Flagged`, `\Answered`, `\Draft` and the
//!   `\Forwarded` extension flag map to the matching [`SystemKeyword`].
//! - Any other non-backslash flag is a custom IMAP keyword and maps to
//!   [`Keyword::Other`] (or [`Keyword::System`] when it spells a system keyword,
//!   e.g. `$Forwarded`, since keywords are case-insensitive).
//! - Other backslash flags (`\Deleted`, `\Recent`, ...) are session or expunge
//!   state, not keywords, and map to nothing.
//! - A custom flag that is not a valid JMAP keyword (RFC 8621 §4.1.1) is dropped
//!   with a warning: a bad flag must not reject the whole message.

use std::collections::BTreeSet;

use imap_client::imap_types::{flag::Flag, IntoStatic};
use posthaste_domain_model::{InvalidKeyword, Keyword, SystemKeyword};
use posthaste_observability::{events, ph_warn};

use crate::ImapAdapterError;

/// The IANA-registered spelling of the forwarded keyword flag, as sent.
const IMAP_KEYWORD_FORWARDED: &str = "$Forwarded";

/// Legacy inbound spelling of `$Forwarded`.
pub(crate) const IMAP_FLAG_FORWARDED: &str = "\\Forwarded";

/// Map fetched IMAP flags into the keyword set Posthaste stores.
pub fn imap_flag_keywords(flags: &[String]) -> BTreeSet<Keyword> {
    flags
        .iter()
        .filter_map(|flag| match keyword_for_imap_flag(flag) {
            Ok(keyword) => keyword,
            Err(error) => {
                ph_warn!(
                    events::IMAP_SYNC_KEYWORD_DROPPED,
                    flag = %flag,
                    error = %error,
                    "dropping IMAP flag that is not a valid keyword"
                );
                None
            }
        })
        .collect()
}

/// One IMAP flag to its keyword. `Ok(None)` for flags that are not keywords.
pub(crate) fn keyword_for_imap_flag(flag: &str) -> Result<Option<Keyword>, InvalidKeyword> {
    if let Some(system) = system_keyword_for_imap_flag(flag) {
        return Ok(Some(Keyword::System(system)));
    }
    if flag.starts_with('\\') {
        return Ok(None);
    }
    Keyword::new(flag).map(Some)
}

fn system_keyword_for_imap_flag(flag: &str) -> Option<SystemKeyword> {
    if flag.eq_ignore_ascii_case(IMAP_FLAG_FORWARDED) {
        return Some(SystemKeyword::Forwarded);
    }

    match Flag::try_from(flag).ok()? {
        Flag::Seen => Some(SystemKeyword::Seen),
        Flag::Flagged => Some(SystemKeyword::Flagged),
        Flag::Answered => Some(SystemKeyword::Answered),
        Flag::Draft => Some(SystemKeyword::Draft),
        _ => None,
    }
}

/// Map keywords to the IMAP flags `UID STORE` sends.
pub fn imap_flags_for_keywords(
    keywords: &BTreeSet<Keyword>,
) -> Result<Vec<Flag<'static>>, ImapAdapterError> {
    keywords.iter().map(imap_flag_for_keyword).collect()
}

fn imap_flag_for_keyword(keyword: &Keyword) -> Result<Flag<'static>, ImapAdapterError> {
    match keyword {
        Keyword::System(system) => Ok(imap_flag_for_system_keyword(*system)),
        // A valid `Keyword` is always a valid IMAP atom (the RFC 8621 and RFC
        // 3501 forbidden sets coincide), so the error arm below should be
        // unreachable. It is kept, rather than `expect`ed, so that a future
        // divergence between the two grammars surfaces as a typed adapter error
        // instead of a panic on a provider-facing path.
        Keyword::Other(other) => Ok(Flag::try_from(other.as_str())
            .map_err(|error| ImapAdapterError::InvalidKeywordFlag {
                keyword: other.as_str().to_string(),
                reason: error.to_string(),
            })?
            .into_static()),
    }
}

fn imap_flag_for_system_keyword(keyword: SystemKeyword) -> Flag<'static> {
    match keyword {
        SystemKeyword::Seen => Flag::Seen,
        SystemKeyword::Flagged => Flag::Flagged,
        SystemKeyword::Answered => Flag::Answered,
        SystemKeyword::Draft => Flag::Draft,
        // Out as the registered `$Forwarded` keyword flag; `\Forwarded` is only
        // accepted inbound (a legacy spelling some servers/earlier builds use).
        SystemKeyword::Forwarded => {
            Flag::try_from(IMAP_KEYWORD_FORWARDED).expect("static IMAP flag is valid")
        }
    }
}

#[cfg(test)]
mod tests;
