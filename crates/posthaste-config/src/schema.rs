use posthaste_domain_model::{
    AccountAppearance, AccountDriver, AccountId, AccountSettings, AccountTransportSettings,
    AppSettings, Appearance, AutomationAction, AutomationRule, AutomationTrigger, CachePolicy,
    DateUnit, DateValue, GlassTheme, ImapTransportSettings, MailQueryCondition, MailQueryField,
    MailQueryGroup, MailQueryGroupOperator, MailQueryOperator, MailQueryRule, MailQueryRuleNode,
    MailQueryValue, MailboxColor, MailboxGroup, MailboxId, MailboxRole, Notifications,
    ProviderAuthKind, ProviderHint, SecretKind, SecretRef, SmartMailbox, SmartMailboxId,
    SmartMailboxKind, SmtpTransportSettings, TagAppearance, ThemeColors, ThemeMode, Timestamp,
    TransportSecurity, UiDensity,
};
use posthaste_observability::{events, ph_warn};
use serde::{Deserialize, Serialize};

mod app;
mod automation;
mod enum_maps;
mod smart_conversions;
mod smart_types;
mod source_conversions;
mod source_types;

pub(crate) use app::AppToml;
#[cfg(test)]
use app::{CachePolicyToml, DaemonToml, LinkToml, LoggingToml};
pub use smart_types::{
    ConditionOperatorToml, ConditionToml, FieldToml, GroupOperatorToml, RuleGroupToml,
    RuleNodeToml, SmartMailboxKindToml, SmartMailboxToml,
};
pub use source_types::{
    AccountAppearanceToml, AutomationActionToml, AutomationRuleToml, AutomationTriggerToml,
    DriverToml, ImapTransportToml, ProviderAuthKindToml, ProviderHintToml, SecretKindToml,
    SecretRefToml, SmtpTransportToml, SourceToml, TransportSecurityToml, TransportToml,
};

use automation::{convert_automation_rule, convert_automation_rule_to_toml};
use smart_conversions::{convert_group_to_toml, convert_rule_group};

/// Reads a TOML `created_at`/`updated_at`. Config load is lenient: a missing
/// value is the epoch, and one that is not RFC 3339 reads as the epoch with a
/// warning rather than failing the whole config. The strict check lives on the
/// API write path, which only ever hands the TOML writer a typed [`Timestamp`].
/// The next save replaces an invalid `created_at` with the epoch, deliberately.
///
/// @spec docs/L1-accounts#toml-schema
fn lenient_timestamp(owner: &str, field: &'static str, raw: Option<&str>) -> Timestamp {
    let Some(raw) = raw else {
        return Timestamp::UNIX_EPOCH;
    };
    raw.parse().unwrap_or_else(|error| {
        ph_warn!(
            events::CONFIG_TIMESTAMP_INVALID,
            owner = %owner,
            field = field,
            value = %raw,
            error = %error,
            "ignoring invalid config timestamp"
        );
        Timestamp::UNIX_EPOCH
    })
}

#[cfg(test)]
mod tests;
