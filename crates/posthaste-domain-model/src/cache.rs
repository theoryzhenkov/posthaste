use serde::{Deserialize, Serialize};

/// Global cache budget and layer eligibility.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachePolicy {
    pub soft_cap_bytes: u64,
    pub hard_cap_bytes: u64,
    pub cache_bodies: bool,
    pub cache_raw_messages: bool,
    pub cache_attachments: bool,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            soft_cap_bytes: 1024 * 1024 * 1024,
            hard_cap_bytes: 2 * 1024 * 1024 * 1024,
            cache_bodies: true,
            cache_raw_messages: false,
            cache_attachments: false,
        }
    }
}
