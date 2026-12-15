//! The wall clock. `posthaste-vocab` is clock-free so the kernel can depend on
//! it; the one place the vocabulary's `Timestamp` meets the system clock is here.

use time::OffsetDateTime;

use crate::Timestamp;

/// The current wall-clock instant.
pub fn timestamp_now() -> Timestamp {
    Timestamp::from_offset_date_time(OffsetDateTime::now_utc())
        .expect("the wall clock is within years 0000-9999")
}
