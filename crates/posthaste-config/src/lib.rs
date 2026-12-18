//! TOML-backed configuration persistence for accounts and smart mailboxes.
//!
//! @spec docs/L1-accounts#config-directory-layout

mod atomic;
pub mod daemon;
mod defaults;
pub mod paths;
mod ports;
mod repository;
mod schema;
#[cfg(test)]
mod test_support;
pub mod validation;

pub use daemon::{load_daemon_settings, read_daemon_settings, DaemonSettings, TlsConfig};
pub use defaults::default_smart_mailboxes;
pub use ports::{
    ConfigDiff, ConfigRepository, ConfigSnapshot, SecretCasOutcome, SecretStore,
    SharedConfigRepository, SharedSecretStore,
};
pub use repository::{validate_config_root, validate_safe_config_id, TomlConfigRepository};
pub use validation::{
    validate_account_settings, validate_automation_drafts, validate_automation_rules,
    validate_default_account_exists, validate_snapshot,
};
