use std::sync::Arc;

use posthaste_domain_model::{
    AccountId, AccountSettings, AppSettings, ConfigError, SecretRef, SecretStoreError,
    SmartMailbox, SmartMailboxId,
};

/// Full in-memory snapshot of all config: app settings, sources, smart mailboxes.
///
/// @spec docs/L1-accounts#configsnapshot
#[derive(Clone, Debug)]
pub struct ConfigSnapshot {
    pub app_settings: AppSettings,
    pub sources: Vec<AccountSettings>,
    pub smart_mailboxes: Vec<SmartMailbox>,
}

/// Delta returned by [`ConfigRepository::reload`]: added, changed, and removed sources.
///
/// @spec docs/L1-accounts#configdiff
#[derive(Clone, Debug)]
pub struct ConfigDiff {
    pub added_sources: Vec<AccountId>,
    pub changed_sources: Vec<AccountId>,
    pub removed_sources: Vec<AccountId>,
}

/// Config persistence boundary for TOML-backed account and smart mailbox storage.
///
/// Implementations must be `Send + Sync` and support concurrent readers.
/// Reads serve from an in-memory snapshot after initialization; writes
/// use atomic write-fsync-rename.
///
/// @spec docs/L1-accounts#configrepository-trait
pub trait ConfigRepository: Send + Sync {
    /// Load a full in-memory snapshot of all config files.
    fn load_snapshot(&self) -> Result<ConfigSnapshot, ConfigError>;

    /// Re-read all config files from disk and return a diff against the cached snapshot.
    ///
    /// @spec docs/L1-accounts#configdiff
    fn reload(&self) -> Result<ConfigDiff, ConfigError>;

    /// Read global application settings.
    fn get_app_settings(&self) -> Result<AppSettings, ConfigError>;
    /// Persist global application settings.
    fn put_app_settings(&self, settings: &AppSettings) -> Result<(), ConfigError>;

    /// List all account configurations.
    fn list_sources(&self) -> Result<Vec<AccountSettings>, ConfigError>;
    /// Look up a single account by ID.
    fn get_source(&self, id: &AccountId) -> Result<Option<AccountSettings>, ConfigError>;
    /// Create an account configuration, rejecting duplicate IDs.
    fn insert_source(&self, source: &AccountSettings) -> Result<(), ConfigError>;
    /// Create or update an account configuration.
    fn save_source(&self, source: &AccountSettings) -> Result<(), ConfigError>;
    /// Delete an account configuration.
    fn delete_source(&self, id: &AccountId) -> Result<(), ConfigError>;

    /// List all smart mailbox configurations.
    fn list_smart_mailboxes(&self) -> Result<Vec<SmartMailbox>, ConfigError>;
    /// Look up a single smart mailbox by ID.
    fn get_smart_mailbox(&self, id: &SmartMailboxId) -> Result<Option<SmartMailbox>, ConfigError>;
    /// Create or update a smart mailbox configuration.
    fn save_smart_mailbox(&self, mailbox: &SmartMailbox) -> Result<(), ConfigError>;
    /// Delete a smart mailbox configuration.
    fn delete_smart_mailbox(&self, id: &SmartMailboxId) -> Result<(), ConfigError>;

    /// Restore all default smart mailboxes without deleting user-created ones.
    ///
    /// @spec docs/L1-accounts#smart-mailbox-defaults
    fn reset_default_smart_mailboxes(&self) -> Result<Vec<SmartMailbox>, ConfigError>;
}

/// Thread-safe handle to a [`ConfigRepository`] implementation.
pub type SharedConfigRepository = Arc<dyn ConfigRepository>;

/// Credential storage abstraction (OS keyring or environment variables).
///
/// @spec docs/L0-accounts#credential-storage
/// @spec docs/L1-api#secret-management
pub trait SecretStore: Send + Sync {
    /// Resolve a secret reference to its plaintext value.
    fn resolve(&self, secret_ref: &SecretRef) -> Result<String, SecretStoreError>;
    /// Store a new secret.
    fn save(&self, secret_ref: &SecretRef, value: &str) -> Result<(), SecretStoreError>;
    /// Replace an existing secret's value.
    fn update(&self, secret_ref: &SecretRef, value: &str) -> Result<(), SecretStoreError>;
    /// Delete a stored secret.
    fn delete(&self, secret_ref: &SecretRef) -> Result<(), SecretStoreError>;

    /// Compare-and-swap an existing secret's value: replace the stored value
    /// with `new_value` only if it currently equals `expected_current`.
    fn update_if_unchanged(
        &self,
        secret_ref: &SecretRef,
        expected_current: &str,
        new_value: &str,
    ) -> Result<SecretCasOutcome, SecretStoreError> {
        let current = self.resolve(secret_ref)?;
        if current != expected_current {
            return Ok(SecretCasOutcome::Mismatch { current });
        }
        self.update(secret_ref, new_value)?;
        Ok(SecretCasOutcome::Swapped)
    }
}

/// Outcome of a [`SecretStore::update_if_unchanged`] compare-and-swap.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum SecretCasOutcome {
    /// The stored value equalled `expected_current` and was replaced.
    Swapped,
    /// The stored value had drifted from `expected_current`; nothing was
    /// written. Carries the current stored value (the winning writer's).
    Mismatch { current: String },
}

/// Thread-safe handle to a [`SecretStore`] implementation.
pub type SharedSecretStore = Arc<dyn SecretStore>;
