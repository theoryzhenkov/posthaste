//! Typed vocabularies for serialized domain strings.

use std::cmp::Ordering;
use std::fmt::{Display, Formatter};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Well-known mailbox roles used by JMAP and local IMAP SPECIAL-USE mapping.
///
/// @spec docs/L1-api#mailbox-metadata
/// @spec docs/L1-accounts#smart-mailbox-defaults
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum MailboxRole {
    #[serde(rename = "inbox")]
    Inbox,
    #[serde(rename = "archive")]
    Archive,
    #[serde(rename = "drafts")]
    Drafts,
    #[serde(rename = "sent")]
    Sent,
    #[serde(rename = "junk")]
    Junk,
    #[serde(rename = "trash")]
    Trash,
    #[serde(rename = "snooze")]
    Snooze,
}

impl MailboxRole {
    pub const ALL: [Self; 7] = [
        Self::Inbox,
        Self::Archive,
        Self::Drafts,
        Self::Sent,
        Self::Junk,
        Self::Trash,
        Self::Snooze,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Archive => "archive",
            Self::Drafts => "drafts",
            Self::Sent => "sent",
            Self::Junk => "junk",
            Self::Trash => "trash",
            Self::Snooze => "snooze",
        }
    }

    /// Whether a provider (JMAP/IMAP) accepts this as a mailbox role.
    /// `Snooze` is Posthaste-local: it lives only as a local override and must
    /// never be written to a server.
    pub fn is_provider_role(self) -> bool {
        self != Self::Snooze
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inbox" => Some(Self::Inbox),
            "archive" => Some(Self::Archive),
            "drafts" => Some(Self::Drafts),
            "sent" => Some(Self::Sent),
            "junk" => Some(Self::Junk),
            "trash" => Some(Self::Trash),
            "snooze" => Some(Self::Snooze),
            _ => None,
        }
    }
}

/// Well-known JMAP system keywords.
///
/// This enum only names the system keywords the domain treats as first-class;
/// other `$`-prefixed keywords are [`Keyword::Other`]. Hold keywords as
/// [`Keyword`], which keeps these in canonical form.
///
/// @spec docs/L1-api#navigation
/// @spec docs/L1-api#application-settings
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum SystemKeyword {
    #[serde(rename = "$seen")]
    Seen,
    #[serde(rename = "$draft")]
    Draft,
    #[serde(rename = "$flagged")]
    Flagged,
    #[serde(rename = "$answered")]
    Answered,
    #[serde(rename = "$forwarded")]
    Forwarded,
}

impl SystemKeyword {
    pub const ALL: [Self; 5] = [
        Self::Seen,
        Self::Draft,
        Self::Flagged,
        Self::Answered,
        Self::Forwarded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seen => "$seen",
            Self::Draft => "$draft",
            Self::Flagged => "$flagged",
            Self::Answered => "$answered",
            Self::Forwarded => "$forwarded",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "$seen" => Some(Self::Seen),
            "$draft" => Some(Self::Draft),
            "$flagged" => Some(Self::Flagged),
            "$answered" => Some(Self::Answered),
            "$forwarded" => Some(Self::Forwarded),
            _ => None,
        }
    }
}

/// Longest keyword RFC 8621 §4.1.1 allows.
const KEYWORD_MAX_LEN: usize = 255;

/// Why a string is not a valid JMAP keyword (RFC 8621 §4.1.1).
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum InvalidKeyword {
    #[error("empty keyword")]
    Empty,
    #[error("keyword longer than {KEYWORD_MAX_LEN} characters")]
    TooLong,
    #[error("keyword contains forbidden character {0:?}")]
    ForbiddenChar(char),
}

/// A JMAP keyword in canonical form: lowercase, RFC 8621 §4.1.1 valid.
///
/// A known system keyword is only ever [`Keyword::System`]; [`OtherKeyword`]
/// refuses those strings, so derived `Eq`/`Hash` agree with equality of the
/// canonical string. `Ord` is the canonical string order (not variant order),
/// so a sorted set reads as a sorted string list. The wire form is a plain
/// string, validated on deserialize.
///
/// @spec docs/L1-api#message-commands
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum Keyword {
    System(SystemKeyword),
    Other(OtherKeyword),
}

/// The wire form is a plain string; utoipa 5 rejects `value_type` as an enum
/// container attribute, so the schema is delegated by hand.
#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for Keyword {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        <String as utoipa::PartialSchema>::schema()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for Keyword {}

/// A valid keyword that is not one of the [`SystemKeyword`]s. Includes unknown
/// `$`-prefixed keywords servers send (`$junk`, `$mdnsent`, ...).
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OtherKeyword(String);

impl OtherKeyword {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Keyword {
    pub const SEEN: Self = Self::System(SystemKeyword::Seen);
    pub const DRAFT: Self = Self::System(SystemKeyword::Draft);
    pub const FLAGGED: Self = Self::System(SystemKeyword::Flagged);
    pub const ANSWERED: Self = Self::System(SystemKeyword::Answered);
    pub const FORWARDED: Self = Self::System(SystemKeyword::Forwarded);

    /// Validates and canonicalizes (lowercases) a keyword.
    pub fn new(value: impl AsRef<str>) -> Result<Self, InvalidKeyword> {
        let value = value.as_ref();
        if value.is_empty() {
            return Err(InvalidKeyword::Empty);
        }
        if value.len() > KEYWORD_MAX_LEN {
            return Err(InvalidKeyword::TooLong);
        }
        if let Some(bad) = value.chars().find(|c| !is_keyword_char(*c)) {
            return Err(InvalidKeyword::ForbiddenChar(bad));
        }
        let canonical = value.to_ascii_lowercase();
        Ok(match SystemKeyword::parse(&canonical) {
            Some(system) => Self::System(system),
            None => Self::Other(OtherKeyword(canonical)),
        })
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::System(system) => system.as_str(),
            Self::Other(other) => other.as_str(),
        }
    }

    /// Test-only constructor; panics on an invalid keyword.
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn test(value: &str) -> Self {
        match Self::new(value) {
            Ok(keyword) => keyword,
            Err(error) => panic!("{error}"),
        }
    }

    /// Test-only keyword set; panics on an invalid keyword.
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn test_set<const N: usize>(values: [&str; N]) -> std::collections::BTreeSet<Self> {
        values.into_iter().map(Self::test).collect()
    }
}

/// RFC 8621 §4.1.1: %x21-7E excluding `( ) { ] % * " \`.
fn is_keyword_char(c: char) -> bool {
    matches!(c, '\x21'..='\x7e') && !matches!(c, '(' | ')' | '{' | ']' | '%' | '*' | '"' | '\\')
}

impl PartialOrd for Keyword {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Keyword {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Display for Keyword {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Keyword {
    type Err = InvalidKeyword;

    fn from_str(value: &str) -> Result<Self, InvalidKeyword> {
        Self::new(value)
    }
}

impl TryFrom<String> for Keyword {
    type Error = InvalidKeyword;

    fn try_from(value: String) -> Result<Self, InvalidKeyword> {
        Self::new(value)
    }
}

impl TryFrom<&str> for Keyword {
    type Error = InvalidKeyword;

    fn try_from(value: &str) -> Result<Self, InvalidKeyword> {
        Self::new(value)
    }
}

impl From<SystemKeyword> for Keyword {
    fn from(system: SystemKeyword) -> Self {
        Self::System(system)
    }
}

impl From<Keyword> for String {
    fn from(keyword: Keyword) -> String {
        match keyword {
            Keyword::System(system) => system.as_str().to_string(),
            Keyword::Other(other) => other.0,
        }
    }
}

#[cfg(test)]
mod tests;
