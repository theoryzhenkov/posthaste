//! Scheduled-send time arithmetic: `send_at` normalization and the
//! monotonic-anchored "now" the outbox compares due-ness against.
//!
//! One mechanism serves undo-send (`send_at = now + delay`) and send-later
//! (`send_at = the chosen time`): the enqueued send op carries `send_at` and
//! the flush simply refuses to push it before then. Everything here is pure
//! instant arithmetic — no I/O.
//!
//! Clock discipline (the same RFC-L2-lifecycle row 10 rider the snooze
//! scheduler applies): due-ness is compared against a monotonic-anchored
//! wall-clock sample, not a raw `SystemTime::now()`. A backward NTP correction
//! can therefore never re-open an already-due boundary, and a forward step
//! during this process's life cannot fire a held send early (eroding the
//! undo window) — the anchored "now" only advances by real elapsed time.
//! A restart re-anchors from the wall clock at that moment (the realistic
//! risk is drift correction on a long-lived process, not boot skew).
//!
//! @spec docs/L1-outbox#operation-model

use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use posthaste_domain_model::Timestamp;

/// Normalize a caller-supplied `send_at` to whole seconds, rounding UP:
/// "not before `send_at`" must hold exactly, so a 10.4s undo window becomes
/// 11s, never 10s. (The instant is already UTC and fixed-width by
/// construction, so the store's lexicographic comparison of the stored column
/// is exact chronological order.)
///
/// A PAST timestamp is accepted and is simply already due — it flushes on the
/// next pass (the pinned choice: past `send_at` sends immediately rather than
/// rejecting, so a client whose clock lags the runtime's can never have an
/// "immediate" send bounce). An unparseable one never gets here: the request
/// type is `Timestamp`, so the API rejects it as malformed at decode.
pub(crate) fn normalize_send_at(requested: Timestamp) -> Result<Timestamp, String> {
    requested
        .ceil_to_second()
        .ok_or_else(|| "sendAt timestamp out of range".to_string())
}

/// Monotonic-anchored wall-clock seconds (the supervisor snooze scheduler's
/// discipline, replicated for the outbox): one wall sample anchored against
/// `Instant::now()` at first use, then advanced only by monotonic elapsed
/// time, so the value never regresses and never jumps forward with an OS
/// clock correction for this process's lifetime.
pub(crate) fn monotonic_now_secs() -> i64 {
    static ANCHOR: OnceLock<(Instant, SystemTime)> = OnceLock::new();
    let &(anchor_instant, anchor_wall) = ANCHOR.get_or_init(|| (Instant::now(), SystemTime::now()));
    let elapsed = Instant::now().saturating_duration_since(anchor_instant);
    anchored_now_secs(anchor_wall, elapsed)
}

/// Pure core of [`monotonic_now_secs`], split out as the declared test seam
/// (mirrors `SupervisorShared::anchored_now_secs`).
pub(crate) fn anchored_now_secs(anchor_wall: SystemTime, elapsed: Duration) -> i64 {
    (anchor_wall + elapsed)
        .duration_since(UNIX_EPOCH)
        .map(|delta| delta.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_second_send_at_rounds_up_to_the_next_second() {
        // Sub-second precision rounds UP so the hold is never shorter than asked.
        assert_eq!(
            normalize_send_at(Timestamp::test("2026-07-07T10:30:00.250Z")).unwrap(),
            Timestamp::test("2026-07-07T10:30:01Z")
        );
        // A whole second is unchanged.
        assert_eq!(
            normalize_send_at(Timestamp::test("2026-07-07T10:30:00Z")).unwrap(),
            Timestamp::test("2026-07-07T10:30:00Z")
        );
        // An offset time is the same instant in UTC.
        assert_eq!(
            normalize_send_at(Timestamp::test("2026-07-07T12:30:00+02:00"))
                .unwrap()
                .to_string(),
            "2026-07-07T10:30:00.000Z"
        );
    }

    #[test]
    fn out_of_range_send_at_is_rejected() {
        assert!(normalize_send_at(Timestamp::test("9999-12-31T23:59:59.500Z")).is_err());
    }

    #[test]
    fn anchored_now_only_advances_with_elapsed_time() {
        let wall = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at_zero = anchored_now_secs(wall, Duration::ZERO);
        let at_ten = anchored_now_secs(wall, Duration::from_secs(10));
        assert_eq!(at_ten - at_zero, 10);
    }
}
