//! Pure decision rules of the store (no database), so that they can be model-checked with
//! Kani (`make kani`) and are the very code the SQL-backed operations call.

// `kani` is set only by `cargo kani`, which rustc's cfg check does not know.
#![allow(unexpected_cfgs)]

use super::MAX_DELEGATION_DEPTH;
use crate::domain::{DeliveryState, Error, ErrorCode, Result};

/// Width of the sliding quota window.
pub(crate) const HOUR_MS: i64 = 3_600_000;

/// A message is expired from `expires_at` on (`now >= expires_at`).
pub(crate) fn is_expired(now: i64, expires_at: i64) -> bool {
    now >= expires_at
}

/// `now + ttl`, saturating so a huge configured lifetime never overflows.
pub(crate) fn deadline(now: i64, ttl_ms: i64) -> i64 {
    now.saturating_add(ttl_ms)
}

/// Start of the quota window: only tasks accepted strictly after it count.
pub(crate) fn window_start(now: i64) -> i64 {
    now.saturating_sub(HOUR_MS)
}

/// Milliseconds until the task accepted at `edge` leaves the window; never negative.
pub(crate) fn quota_retry_after(edge: i64, now: i64) -> i64 {
    edge.saturating_add(HOUR_MS).saturating_sub(now).max(0)
}

/// Depth of a task sent with `parent_depth` as parent (`None`: no parent, hop 1).
pub(crate) fn next_depth(parent_depth: Option<i64>) -> Result<i64> {
    match checked_depth(parent_depth) {
        Some(d) => Ok(d),
        None => Err(Error::new(
            ErrorCode::DelegationTooDeep,
            format!("delegation chain would exceed {MAX_DELEGATION_DEPTH} hops"),
        )),
    }
}

/// `Some(depth)` when it stays within `MAX_DELEGATION_DEPTH`.
pub(crate) fn checked_depth(parent_depth: Option<i64>) -> Option<i64> {
    parent_depth
        .map_or(Some(1), |d| d.checked_add(1))
        .filter(|d| (1..=MAX_DELEGATION_DEPTH).contains(d))
}

/// What a conditional delivery transition does for a message in `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepDecision {
    /// The attempt was released: it must not touch the message any more.
    Stale,
    /// Already in the target state: same result, nothing changes.
    Repeat,
    Expired,
    /// Not allowed from `state`.
    Invalid,
    /// Run the conditional UPDATE.
    Apply,
}

/// Decide a transition `state -> to` that the caller allows `from`.
pub(crate) fn decide_step(
    state: DeliveryState,
    from: &[DeliveryState],
    to: DeliveryState,
    now: i64,
    expires_at: i64,
) -> StepDecision {
    if state == DeliveryState::Pending && to != DeliveryState::Pending {
        StepDecision::Stale
    } else if state == to {
        StepDecision::Repeat
    } else if state == DeliveryState::Expired
        || (to == DeliveryState::Dispatching && is_expired(now, expires_at))
    {
        StepDecision::Expired
    } else if !from.contains(&state) || !state.can_become(to) {
        StepDecision::Invalid
    } else {
        StepDecision::Apply
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_limit() {
        assert_eq!(next_depth(None).unwrap(), 1);
        assert_eq!(next_depth(Some(4)).unwrap(), 5);
        assert_eq!(
            next_depth(Some(5)).unwrap_err().code,
            ErrorCode::DelegationTooDeep
        );
        assert!(next_depth(Some(i64::MAX)).is_err());
    }

    #[test]
    fn quota_retry_is_time_to_leave_the_window() {
        assert_eq!(quota_retry_after(1_000, 1_000), HOUR_MS);
        assert_eq!(quota_retry_after(0, HOUR_MS), 0);
        assert_eq!(window_start(HOUR_MS), 0);
    }

    #[test]
    fn expiry_boundary() {
        assert!(!is_expired(9, 10));
        assert!(is_expired(10, 10));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const ALL: [DeliveryState; 7] = [
        DeliveryState::Pending,
        DeliveryState::Claimed,
        DeliveryState::Dispatching,
        DeliveryState::Delivered,
        DeliveryState::Unknown,
        DeliveryState::Expired,
        DeliveryState::Rejected,
    ];

    fn any_state() -> DeliveryState {
        let i: usize = kani::any();
        kani::assume(i < ALL.len());
        ALL[i]
    }

    #[kani::proof]
    fn expiry_boundary() {
        let (now, at): (i64, i64) = (kani::any(), kani::any());
        assert_eq!(is_expired(now, at), !(now < at));
        assert!(is_expired(at, at));
        kani::assume(at > i64::MIN);
        assert!(!is_expired(at - 1, at));
    }

    #[kani::proof]
    fn deadline_never_overflows_and_never_precedes_now() {
        let (now, ttl): (i64, i64) = (kani::any(), kani::any());
        kani::assume(ttl >= 0);
        assert!(deadline(now, ttl) >= now);
    }

    #[kani::proof]
    fn quota_window_arithmetic() {
        let (now, edge): (i64, i64) = (kani::any(), kani::any());
        kani::assume(now >= 0 && now <= i64::MAX / 2);
        let start = window_start(now);
        assert!(start <= now);
        // An edge task counted in the window (start < edge <= now) leaves within an hour.
        kani::assume(edge > start && edge <= now);
        let r = quota_retry_after(edge, now);
        assert!(r >= 0 && r <= HOUR_MS);
        // At the retry time the task is no longer counted.
        assert!(window_start(now + r) >= edge);
    }

    #[kani::proof]
    fn depth_is_bounded_and_grows_by_one() {
        let parent: Option<i64> = if kani::any() { Some(kani::any()) } else { None };
        match checked_depth(parent) {
            Some(d) => {
                assert!(d >= 1 && d <= MAX_DELEGATION_DEPTH);
                assert_eq!(d, parent.map_or(1, |p| p + 1));
            }
            None => assert!(parent.is_some_and(|p| p >= MAX_DELEGATION_DEPTH || p < 0)),
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn step_decision_respects_the_contract() {
        let (state, to) = (any_state(), any_state());
        let (now, at): (i64, i64) = (kani::any(), kani::any());
        // The allowed-from sets the store really uses (delivery.rs).
        const FROM: [&[DeliveryState]; 3] = [
            &[DeliveryState::Claimed],
            &[DeliveryState::Dispatching],
            &[DeliveryState::Dispatching, DeliveryState::Unknown],
        ];
        let k: usize = kani::any();
        kani::assume(k < FROM.len());
        let from = FROM[k];
        match decide_step(state, from, to, now, at) {
            StepDecision::Apply => {
                assert!(state.can_become(to) && from.contains(&state));
                assert!(!state.is_terminal());
                assert!(state != DeliveryState::Pending || to == DeliveryState::Pending);
                assert!(to != DeliveryState::Dispatching || now < at);
            }
            StepDecision::Stale => assert!(state == DeliveryState::Pending && to != state),
            StepDecision::Repeat => assert!(state == to),
            StepDecision::Expired => {
                assert!(state == DeliveryState::Expired || is_expired(now, at))
            }
            StepDecision::Invalid => {}
        }
    }

    #[kani::proof]
    fn delivery_machine_matches_the_contract() {
        let (a, b) = (any_state(), any_state());
        if a.is_terminal() {
            assert!(!a.can_become(b));
        }
        if a.can_become(b) {
            assert!(a != b);
            // Expiry only cuts off messages nobody has taken over yet.
            assert!(
                b != DeliveryState::Expired
                    || matches!(a, DeliveryState::Pending | DeliveryState::Claimed)
            );
            // `unknown` is only resolved by evidence of delivery.
            assert!(a != DeliveryState::Unknown || b == DeliveryState::Delivered);
            // Nothing is ever claimed except from pending.
            assert!(b != DeliveryState::Claimed || a == DeliveryState::Pending);
        }
    }
}
