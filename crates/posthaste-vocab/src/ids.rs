//! Closed string-id newtypes: non-empty by construction.

use std::fmt::Display;

use thiserror::Error;

/// Error returned when an identifier is constructed from an empty string.
///
/// Identifiers are closed: an empty id is not constructible, so the value is
/// rejected at the boundary that parsed it (store row, provider response, API
/// input) rather than carried inward.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("empty {kind} id")]
pub struct EmptyId {
    kind: &'static str,
}

impl EmptyId {
    /// For `string_id!` expansions in other crates; not part of the API.
    #[doc(hidden)]
    pub const fn for_kind(kind: &'static str) -> Self {
        Self { kind }
    }

    /// The name of the id type that rejected the empty string.
    pub fn kind(&self) -> &'static str {
        self.kind
    }
}

/// Builds an id as `{prefix}{rest}` for locally-derived ids (`imap:...`,
/// `conv-...`). The one place the "non-empty by construction" invariant is
/// asserted: `prefix` must be a non-empty literal, which makes the result
/// non-empty whatever `rest` is.
pub fn prefixed_id<T>(prefix: &'static str, rest: impl Display) -> T
where
    T: TryFrom<String, Error = EmptyId>,
{
    debug_assert!(!prefix.is_empty(), "prefixed_id needs a non-empty prefix");
    T::try_from(format!("{prefix}{rest}")).expect("a non-empty prefix makes the id non-empty")
}

/// Generates a closed newtype wrapper around `String` for type-safe identifiers.
///
/// The field is private and there is no `Default` or infallible `From`: an
/// empty id cannot be built, deserialized, or parsed. The wire form stays a
/// plain JSON string.
///
/// The expansion contains no `cfg(feature = ..)`, because a `cfg` inside a
/// `macro_rules!` body is evaluated in the *calling* crate. A caller that wants
/// a `ToSchema` derive or a test constructor adds them itself (see
/// [`string_id_test_ctor!`]); this crate's own ids do so through `vocab_id!`.
#[macro_export]
macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, ::serde::Serialize, ::serde::Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Builds an id, rejecting the empty string.
            pub fn new(value: impl Into<String>) -> Result<Self, $crate::EmptyId> {
                let value = value.into();
                if value.is_empty() {
                    Err($crate::EmptyId::for_kind(stringify!($name)))
                } else {
                    Ok(Self(value))
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl TryFrom<String> for $name {
            type Error = $crate::EmptyId;

            fn try_from(value: String) -> Result<Self, $crate::EmptyId> {
                Self::new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = $crate::EmptyId;

            fn try_from(value: &str) -> Result<Self, $crate::EmptyId> {
                Self::new(value)
            }
        }

        impl std::str::FromStr for $name {
            type Err = $crate::EmptyId;

            fn from_str(value: &str) -> Result<Self, $crate::EmptyId> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.0
            }
        }
    };
}

/// Adds the panicking `X::test(..)` constructor to an id made by [`string_id!`].
/// Wrap the call in the `cfg` that should gate it:
///
/// ```ignore
/// #[cfg(any(test, feature = "test-support"))]
/// posthaste_vocab::string_id_test_ctor!(OperationId);
/// ```
#[macro_export]
macro_rules! string_id_test_ctor {
    ($name:ident) => {
        impl $name {
            /// Test-only constructor; panics on an empty string.
            #[track_caller]
            pub fn test(value: impl Into<String>) -> Self {
                match Self::new(value) {
                    Ok(id) => id,
                    Err(error) => panic!("{error}"),
                }
            }
        }
    };
}

/// [`string_id!`] plus this crate's feature-gated extras, whose `cfg`s are
/// evaluated here, in the crate that declares the features.
macro_rules! vocab_id {
    ($(#[$meta:meta])* $name:ident) => {
        string_id!(
            $(#[$meta])*
            #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
            #[cfg_attr(feature = "openapi", schema(value_type = String))]
            $name
        );

        #[cfg(any(test, feature = "test-support"))]
        string_id_test_ctor!($name);
    };
}

vocab_id!(
    /// Opaque server-assigned identifier for a mail account.
    ///
    /// @spec docs/L0-accounts#the-invariant
    AccountId
);

vocab_id!(
    /// Opaque server-assigned identifier for a mailbox (folder or label).
    ///
    /// @spec docs/L1-jmap#core-types
    MailboxId
);

vocab_id!(
    /// Opaque server-assigned identifier for a single email message.
    ///
    /// @spec docs/L1-jmap#core-types
    MessageId
);

vocab_id!(
    /// Opaque server-assigned identifier for a JMAP thread.
    ///
    /// @spec docs/L1-jmap#core-types
    ThreadId
);

vocab_id!(
    /// Opaque server-assigned identifier for a binary blob (attachment or body content).
    ///
    /// @spec docs/L1-jmap#methods-used
    BlobId
);

vocab_id!(
    /// Locally-derived identifier for a conversation (cross-source thread grouping).
    ///
    /// @spec docs/L1-sync#conversation-pagination
    ConversationId
);

vocab_id!(
    /// Identifier for a smart mailbox (saved query with display metadata).
    ///
    /// @spec docs/L1-search#smart-mailbox-data-model
    SmartMailboxId
);

vocab_id!(
    /// Identifier of one authored message (draft or send) for its whole life.
    /// Minted by the backend when a compose session starts, never by a client.
    ///
    /// @spec docs/kernel/L2-authored-mail#1-identity
    LocalId
);

vocab_id!(
    /// A provider's identifier for one stored copy of a message (JMAP email
    /// id, IMAP-derived id).
    ///
    /// @spec docs/kernel/L1-kernel#5-identity
    ProviderId
);

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn new_rejects_empty_and_names_the_kind() {
        let error = AccountId::new("").unwrap_err();

        assert_eq!(error.kind(), "AccountId");
        assert_eq!(error.to_string(), "empty AccountId id");
        assert_eq!(MessageId::new("m1").unwrap().as_str(), "m1");
    }

    #[test]
    fn try_from_and_from_str_reject_empty() {
        assert!(MailboxId::try_from(String::new()).is_err());
        assert!(MailboxId::try_from("").is_err());
        assert!("".parse::<MailboxId>().is_err());
        assert_eq!(
            MailboxId::try_from("inbox").unwrap(),
            "inbox".parse::<MailboxId>().unwrap()
        );
    }

    #[test]
    fn deserializing_an_empty_string_fails() {
        let error = serde_json::from_str::<ThreadId>("\"\"").unwrap_err();

        assert!(error.to_string().contains("empty ThreadId id"), "{error}");
    }

    #[test]
    fn serde_round_trip_is_a_plain_json_string() {
        let id = BlobId::new("blob-1").unwrap();

        let json = serde_json::to_string(&id).unwrap();

        assert_eq!(json, "\"blob-1\"");
        assert_eq!(serde_json::from_str::<BlobId>(&json).unwrap(), id);
    }

    #[test]
    fn id_is_rejected_inside_a_containing_struct() {
        let result = serde_json::from_str::<Vec<SmartMailboxId>>("[\"a\", \"\"]");

        assert!(result.is_err());
    }
}
