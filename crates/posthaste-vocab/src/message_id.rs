//! The `Message-ID` header of an authored message.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::LocalId;

const DOMAIN_SUFFIX: &str = "@posthaste.invalid>";

/// The `Message-ID` header value of an authored message: `<hex(LocalId)@posthaste.invalid>`.
///
/// Derived from the [`LocalId`] by [`MessageIdHeader::from_local`], the one
/// constructor, so every dispatch attempt and every draft copy of a message
/// carries the same value. The id is hex-encoded, so any `LocalId` yields a
/// valid, injective header (an exact lookup can never confuse two messages),
/// and `.invalid` is the reserved TLD of RFC 2606, so it can never collide with
/// a real sender's ids. Deserializing re-checks the shape.
///
/// @spec docs/kernel/L2-authored-mail#1-identity
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct MessageIdHeader(String);

/// A string that is not the output of [`MessageIdHeader::from_local`].
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("not a posthaste Message-ID: {0:?}")]
pub struct InvalidMessageIdHeader(String);

impl MessageIdHeader {
    pub fn from_local(id: &LocalId) -> Self {
        let mut value = String::with_capacity(id.as_str().len() * 2 + DOMAIN_SUFFIX.len() + 1);
        value.push('<');
        for byte in id.as_str().bytes() {
            // writing to a `String` cannot fail
            let _ = write!(value, "{byte:02x}");
        }
        value.push_str(DOMAIN_SUFFIX);
        Self(value)
    }

    /// The header value, angle brackets included.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The normalized form: no angle brackets, no surrounding whitespace.
    pub fn normalized(&self) -> &str {
        Self::normalize(&self.0)
    }

    /// The one normalization of a `Message-ID` value. Base stores and compares
    /// this form, so JMAP's `messageId` (no brackets) and an IMAP header
    /// (brackets) are equal.
    ///
    /// @spec docs/kernel/L2-sync#4-applying
    pub fn normalize(raw: &str) -> &str {
        let trimmed = raw.trim();
        trimmed
            .strip_prefix('<')
            .and_then(|rest| rest.strip_suffix('>'))
            .unwrap_or(trimmed)
    }

    /// Whether `raw`, a `Message-ID` as base or a provider reports it, is this one.
    pub fn matches(&self, raw: &str) -> bool {
        Self::normalize(raw) == self.normalized()
    }
}

impl TryFrom<String> for MessageIdHeader {
    type Error = InvalidMessageIdHeader;

    fn try_from(value: String) -> Result<Self, InvalidMessageIdHeader> {
        let hex = value
            .strip_prefix('<')
            .and_then(|rest| rest.strip_suffix(DOMAIN_SUFFIX));
        match hex {
            Some(hex)
                if !hex.is_empty()
                    && hex.len() % 2 == 0
                    && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                Ok(Self(value))
            }
            _ => Err(InvalidMessageIdHeader(value)),
        }
    }
}

impl From<MessageIdHeader> for String {
    fn from(value: MessageIdHeader) -> String {
        value.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_is_pinned() {
        let id = LocalId::new("m1").unwrap();

        assert_eq!(
            MessageIdHeader::from_local(&id).as_str(),
            "<6d31@posthaste.invalid>"
        );
    }

    #[test]
    fn matching_ignores_brackets_and_whitespace() {
        let header = MessageIdHeader::from_local(&LocalId::new("m1").unwrap());

        assert_eq!(header.normalized(), "6d31@posthaste.invalid");
        for raw in [
            "<6d31@posthaste.invalid>",
            "6d31@posthaste.invalid",
            " <6d31@posthaste.invalid> ",
        ] {
            assert!(header.matches(raw), "{raw}");
        }
        for raw in ["<6d32@posthaste.invalid>", "", "<6d31@posthaste.invalid"] {
            assert!(!header.matches(raw), "{raw}");
        }
    }

    #[test]
    fn odd_local_ids_stay_valid_and_distinct() {
        let a = MessageIdHeader::from_local(&LocalId::new("a b@c>").unwrap());
        let b = MessageIdHeader::from_local(&LocalId::new("a b@c<").unwrap());

        assert_ne!(a, b);
        assert_eq!(
            MessageIdHeader::try_from(String::from(a.clone())).unwrap(),
            a
        );
    }

    #[test]
    fn deserializing_checks_the_shape() {
        assert!(serde_json::from_str::<MessageIdHeader>("\"<6d31@posthaste.invalid>\"").is_ok());
        for bad in [
            "\"m1\"",
            "\"<6d3@posthaste.invalid>\"",
            "\"<zz@posthaste.invalid>\"",
            "\"<@posthaste.invalid>\"",
        ] {
            assert!(
                serde_json::from_str::<MessageIdHeader>(bad).is_err(),
                "{bad}"
            );
        }
    }
}
