use serde::{Deserialize, Serialize};

use crate::{
    AccountSettings, AccountTransportSettings, ImapTransportSettings, ProviderHint,
    SmtpTransportSettings, TransportSecurity,
};

/// Provider family independent of the account driver/protocol.
///
/// `AccountDriver` selects the runtime protocol. `ProviderKind` selects the
/// vendor/family OAuth and transport defaults applied within that protocol.
mod kind_profile;
mod oauth_policy;

pub use kind_profile::{ProviderKind, ProviderProfile};
pub use oauth_policy::{OAuthDefaultMailTransport, OAuthOpenIdIssuerPolicy, OAuthProviderPolicy};

#[cfg(test)]
mod tests;
