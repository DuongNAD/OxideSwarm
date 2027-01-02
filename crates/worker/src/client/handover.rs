//! Worker-side master handover tracking: epoch monotonicity (D5) and authenticated redirect
//! following (D6) for design 0127.
//!
//! Kept in its own module so `client/session.rs` stays well below the 3,000-line ceiling and
//! `WorkerClient::run` stays under its allowlisted line budget.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use rusty_grid_core::error::GridError;
use rusty_grid_core::handover::{
    parse_handover_notice, parse_master_epoch, HandoverNotice, MAX_MOVES_PER_MINUTE,
};

const MOVE_RATE_WINDOW: Duration = Duration::from_secs(60);

/// Maximum total time a worker keeps running tasks alive across repeated authenticated
/// `[oxs-moving v1]` answers from a handover signpost (design 0127 D6).
pub(super) const HANDOVER_MOVING_MAX_RESUME_HOLD: Duration = Duration::from_secs(5 * 60);

/// Tracks the worker's session-resume grace window across disconnects and renews it on
/// authenticated `[oxs-moving v1]` replies up to `started_at + 5 min` (design 0127 D6).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ResumeWindowState {
    deadline: Option<tokio::time::Instant>,
    started_at: Option<tokio::time::Instant>,
    duration: Duration,
}

impl ResumeWindowState {
    pub(super) fn start(&mut self, now: tokio::time::Instant, duration: Duration) {
        if duration.is_zero() {
            self.clear();
            return;
        }
        self.started_at = Some(now);
        self.duration = duration;
        self.deadline = Some(now + duration);
    }

    pub(super) fn clear(&mut self) {
        self.deadline = None;
        self.started_at = None;
        self.duration = Duration::ZERO;
    }

    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    pub(super) fn is_active(&self, now: tokio::time::Instant) -> bool {
        self.deadline.is_some_and(|d| now < d)
    }

    pub(super) fn is_expired(&self, now: tokio::time::Instant) -> bool {
        self.deadline.is_some_and(|d| now >= d)
    }

    /// Renews the active resume deadline to `min(now + window, started_at + 5 min)` when an
    /// authenticated signpost answers `[oxs-moving v1]` (design 0127 D6).
    pub(super) fn renew_on_moving(&mut self, now: tokio::time::Instant) -> bool {
        let (Some(started_at), Some(current)) = (self.started_at, self.deadline) else {
            return false;
        };
        if now >= current || self.duration.is_zero() {
            return false;
        }
        let ceiling = started_at + HANDOVER_MOVING_MAX_RESUME_HOLD;
        let renewed = (now + self.duration).min(ceiling);
        if renewed > current {
            self.deadline = Some(renewed);
            return true;
        }
        false
    }
}

/// Event reported once after a worker follows a master handover and completes its first accepted
/// registration on the new master (design 0127 D6; also consumed by Android AN2 / design 0128).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterHandoverEvent {
    /// Previous master address before the handover.
    pub old_master_addr: String,
    /// Newly registered master address that proved the cluster's identity.
    pub new_master_addr: String,
    /// Handover epoch announced by the new master.
    pub epoch: u64,
    /// Full ordered candidate list carried by the signpost (`1..=4`).
    pub all_addrs: Vec<String>,
}

/// Callback invoked once after the first accepted registration on a new master following a
/// handover redirect (design 0127 D6).
#[derive(Clone)]
pub struct MasterHandoverCallback(pub Arc<dyn Fn(&MasterHandoverEvent) + Send + Sync>);

impl fmt::Debug for MasterHandoverCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterHandoverCallback(..)")
    }
}

/// Decision returned by [`WorkerHandoverState::on_connection_error`] to drive `WorkerClient::run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HandoverAction {
    /// Ordinary connection or registration error; apply normal worker backoff / handling.
    NotHandover,
    /// Signpost answered `[oxs-moving v1]`: master is mid-move; keep resume window and retry.
    Moving,
    /// Switched active target address to a handover candidate; dial immediately without backoff
    /// while preserving `resume_deadline` and running tasks.
    DialImmediately { target: String, epoch: u64 },
}

#[derive(Debug, Clone)]
struct PendingHandoverMove {
    from_addr: String,
    target_epoch: u64,
    candidates: Vec<String>,
    next_index: usize,
}

/// Per-worker handover state machine implementing design 0127 D5 and D6.
#[derive(Debug)]
pub(super) struct WorkerHandoverState {
    active_master_addr: String,
    highest_seen_epoch: u64,
    recent_moves: VecDeque<Instant>,
    pending_move: Option<PendingHandoverMove>,
}

impl WorkerHandoverState {
    pub(super) fn new(initial_master_addr: String, initial_epoch: u64) -> Self {
        Self {
            active_master_addr: initial_master_addr,
            highest_seen_epoch: initial_epoch,
            recent_moves: VecDeque::new(),
            pending_move: None,
        }
    }

    pub(super) fn current_master_addr(&self) -> String {
        self.active_master_addr.clone()
    }

    pub(super) fn highest_seen_epoch(&self) -> u64 {
        self.highest_seen_epoch
    }

    /// Verifies `RegisterAck`'s announced `master-epoch=<n>` against monotonicity (D5) and,
    /// when a handover move was in progress, commits the move and returns the event to report via
    /// [`MasterHandoverCallback`].
    pub(super) fn on_register_accepted(
        &mut self,
        ack_message: Option<&str>,
    ) -> Result<Option<MasterHandoverEvent>, GridError> {
        let announced_epoch = parse_master_epoch(ack_message).unwrap_or(0);
        let required_epoch = self
            .highest_seen_epoch
            .max(self.pending_move.as_ref().map_or(0, |p| p.target_epoch));
        if announced_epoch < required_epoch {
            return Err(GridError::HandshakeFailed(format!(
                "Refusing stale master at epoch {announced_epoch} \
                 (worker has already seen epoch {required_epoch} for this cluster; \
                 refusing a restored backup of an older master)"
            )));
        }
        self.highest_seen_epoch = self.highest_seen_epoch.max(announced_epoch);

        let Some(pending) = self.pending_move.take() else {
            return Ok(None);
        };
        let event = MasterHandoverEvent {
            old_master_addr: pending.from_addr,
            new_master_addr: self.active_master_addr.clone(),
            epoch: announced_epoch.max(pending.target_epoch),
            all_addrs: pending.candidates,
        };
        Ok(Some(event))
    }

    /// Inspects a connection or registration error to handle `[oxs-moving v1]`,
    /// `[oxs-moved v1 ...]`, candidate failover, and loop / rate-limit protection (D6).
    pub(super) fn on_connection_error(
        &mut self,
        err: &GridError,
        is_authenticated: bool,
        now: Instant,
    ) -> HandoverAction {
        if let GridError::RegistrationRejected(reason) = err {
            if let Some(notice) = parse_handover_notice(reason) {
                return match notice {
                    HandoverNotice::Moving => {
                        if !is_authenticated {
                            return HandoverAction::NotHandover;
                        }
                        info!(
                            master = %self.active_master_addr,
                            "Master announced an in-progress handover; retrying while keeping running tasks"
                        );
                        HandoverAction::Moving
                    }
                    HandoverNotice::Moved(moved) => {
                        self.handle_moved_notice(moved.epoch, moved.to, is_authenticated, now)
                    }
                };
            }
        }

        // Any other error (AuthFailed for wrong key/secret, ConnectionRefused, Timeout, stale
        // epoch) while probing handover candidates tries the next candidate, or reverts to the
        // previous address if all candidates fail so we never commit an untrusted target.
        self.advance_or_revert_pending(err)
    }

    fn handle_moved_notice(
        &mut self,
        epoch: u64,
        to: Vec<String>,
        is_authenticated: bool,
        now: Instant,
    ) -> HandoverAction {
        if !is_authenticated {
            warn!(
                master = %self.active_master_addr,
                epoch,
                "Refusing master handover redirect over an unauthenticated connection (D6 requires a pinned master key or cluster secret)"
            );
            return HandoverAction::NotHandover;
        }

        let min_epoch = self
            .highest_seen_epoch
            .max(self.pending_move.as_ref().map_or(0, |p| p.target_epoch));
        if epoch <= min_epoch {
            warn!(
                master = %self.active_master_addr,
                offered_epoch = epoch,
                min_epoch,
                "Refusing master handover redirect to non-increasing epoch"
            );
            return self.advance_or_revert_pending(&GridError::RegistrationRejected(format!(
                "stale handover epoch {epoch} <= {min_epoch}"
            )));
        }

        while self
            .recent_moves
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= MOVE_RATE_WINDOW)
        {
            self.recent_moves.pop_front();
        }
        if self.recent_moves.len() >= MAX_MOVES_PER_MINUTE {
            warn!(
                master = %self.active_master_addr,
                offered_epoch = epoch,
                max_per_min = MAX_MOVES_PER_MINUTE,
                "Refusing master handover redirect: exceeded 3 moves in 60 seconds (possible signpost loop)"
            );
            if let Some(pending) = self.pending_move.take() {
                self.active_master_addr = pending.from_addr;
            }
            return HandoverAction::NotHandover;
        }

        self.recent_moves.push_back(now);
        let from_addr = self
            .pending_move
            .as_ref()
            .map(|p| p.from_addr.clone())
            .unwrap_or_else(|| self.active_master_addr.clone());
        let first_target = to[0].clone();
        self.active_master_addr = first_target.clone();
        self.pending_move = Some(PendingHandoverMove {
            from_addr,
            target_epoch: epoch,
            candidates: to,
            next_index: 1,
        });
        info!(
            target = %first_target,
            epoch,
            "Master moved; dialing new master address immediately while keeping running tasks"
        );
        HandoverAction::DialImmediately {
            target: first_target,
            epoch,
        }
    }

    fn advance_or_revert_pending(&mut self, err: &GridError) -> HandoverAction {
        let Some(pending) = self.pending_move.as_mut() else {
            return HandoverAction::NotHandover;
        };
        if pending.next_index < pending.candidates.len() {
            let next_target = pending.candidates[pending.next_index].clone();
            let epoch = pending.target_epoch;
            pending.next_index += 1;
            self.active_master_addr = next_target.clone();
            warn!(
                error = %err,
                next_target = %next_target,
                epoch,
                "Handover target failed; trying next address in signpost list"
            );
            return HandoverAction::DialImmediately {
                target: next_target,
                epoch,
            };
        }
        let prev = pending.from_addr.clone();
        self.pending_move = None;
        self.active_master_addr = prev.clone();
        warn!(
            error = %err,
            previous_master = %prev,
            "All handover target addresses failed authentication or connection; keeping previous master address"
        );
        HandoverAction::NotHandover
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::handover::format_moved_refusal;

    #[test]
    fn refuses_unauthenticated_redirect() {
        let mut st = WorkerHandoverState::new("127.0.0.1:8088".into(), 0);
        let msg = format_moved_refusal(1, &["192.0.2.10:8088".into()]).unwrap();
        let action =
            st.on_connection_error(&GridError::RegistrationRejected(msg), false, Instant::now());
        assert_eq!(action, HandoverAction::NotHandover);
        assert_eq!(st.current_master_addr(), "127.0.0.1:8088");
    }

    #[test]
    fn follows_authenticated_move_and_commits_on_register_ack() {
        let mut st = WorkerHandoverState::new("192.0.2.1:8088".into(), 0);
        let msg = format_moved_refusal(2, &["192.0.2.10:8088".into()]).unwrap();
        let action =
            st.on_connection_error(&GridError::RegistrationRejected(msg), true, Instant::now());
        assert_eq!(
            action,
            HandoverAction::DialImmediately {
                target: "192.0.2.10:8088".into(),
                epoch: 2,
            }
        );
        assert_eq!(st.current_master_addr(), "192.0.2.10:8088");

        // Stale epoch on target is refused.
        let stale = st.on_register_accepted(Some("features=mobile-telemetry,master-epoch=1"));
        assert!(stale.is_err());

        // Matching epoch commits and emits event once.
        let ev = st
            .on_register_accepted(Some("features=mobile-telemetry,master-epoch=2"))
            .expect("accepted")
            .expect("event emitted");
        assert_eq!(ev.old_master_addr, "192.0.2.1:8088");
        assert_eq!(ev.new_master_addr, "192.0.2.10:8088");
        assert_eq!(ev.epoch, 2);
        assert_eq!(st.highest_seen_epoch(), 2);

        // Subsequent register at same epoch emits no duplicate event, and lower epoch is refused.
        assert_eq!(
            st.on_register_accepted(Some("features=master-epoch=2"))
                .unwrap(),
            None
        );
        assert!(st
            .on_register_accepted(Some("features=master-epoch=1"))
            .is_err());
        assert!(st.on_register_accepted(None).is_err());
    }

    #[test]
    fn wrong_key_tries_next_candidate_then_reverts() {
        let mut st = WorkerHandoverState::new("192.0.2.1:8088".into(), 0);
        let msg =
            format_moved_refusal(1, &["192.0.2.2:8088".into(), "192.0.2.3:8088".into()]).unwrap();
        let now = Instant::now();
        assert_eq!(
            st.on_connection_error(&GridError::RegistrationRejected(msg), true, now),
            HandoverAction::DialImmediately {
                target: "192.0.2.2:8088".into(),
                epoch: 1,
            }
        );
        // First candidate fails auth -> immediately tries second candidate.
        assert_eq!(
            st.on_connection_error(&GridError::AuthFailed("wrong key".into()), true, now),
            HandoverAction::DialImmediately {
                target: "192.0.2.3:8088".into(),
                epoch: 1,
            }
        );
        // Second candidate also fails auth -> reverts to original address.
        assert_eq!(
            st.on_connection_error(&GridError::AuthFailed("wrong key".into()), true, now),
            HandoverAction::NotHandover
        );
        assert_eq!(st.current_master_addr(), "192.0.2.1:8088");
    }

    #[test]
    fn rejects_same_epoch_and_escalating_signpost_loops() {
        let now = Instant::now();

        // 1. Same-epoch loop: A -> B (epoch 2), B -> A (epoch 2).
        let mut st1 = WorkerHandoverState::new("192.0.2.1:8088".into(), 0);
        let to_b = format_moved_refusal(2, &["192.0.2.2:8088".into()]).unwrap();
        assert!(matches!(
            st1.on_connection_error(&GridError::RegistrationRejected(to_b), true, now),
            HandoverAction::DialImmediately { .. }
        ));
        let back_a = format_moved_refusal(2, &["192.0.2.1:8088".into()]).unwrap();
        assert_eq!(
            st1.on_connection_error(&GridError::RegistrationRejected(back_a), true, now),
            HandoverAction::NotHandover
        );
        assert_eq!(st1.current_master_addr(), "192.0.2.1:8088");

        // 2. Escalating-epoch loop: stopped at 4th move inside 60 seconds (cap = 3/min).
        let mut st2 = WorkerHandoverState::new("192.0.2.1:8088".into(), 0);
        for epoch in 1..=3 {
            let target = format!("192.0.2.{}:8088", epoch + 1);
            let msg = format_moved_refusal(epoch, &[target]).unwrap();
            assert!(matches!(
                st2.on_connection_error(&GridError::RegistrationRejected(msg), true, now),
                HandoverAction::DialImmediately { .. }
            ));
        }
        let fourth = format_moved_refusal(4, &["192.0.2.9:8088".into()]).unwrap();
        assert_eq!(
            st2.on_connection_error(&GridError::RegistrationRejected(fourth), true, now),
            HandoverAction::NotHandover
        );
        assert_eq!(st2.current_master_addr(), "192.0.2.1:8088");
    }

    #[test]
    fn moving_renews_resume_window_up_to_five_minute_cap() {
        let mut win = ResumeWindowState::default();
        let t0 = tokio::time::Instant::now();
        win.start(t0, Duration::from_secs(30));
        assert_eq!(win.deadline(), Some(t0 + Duration::from_secs(30)));

        // At t0 + 20s an authenticated Moving answer extends deadline to t0 + 50s.
        assert!(win.renew_on_moving(t0 + Duration::from_secs(20)));
        assert_eq!(win.deadline(), Some(t0 + Duration::from_secs(50)));

        // Repeated Moving answers keep extending past the initial 30s window,
        // but never beyond started_at + 5 minutes (300s).
        let mut t = t0 + Duration::from_secs(40);
        while t < t0 + Duration::from_secs(300) {
            win.renew_on_moving(t);
            t += Duration::from_secs(20);
        }
        assert_eq!(
            win.deadline(),
            Some(t0 + HANDOVER_MOVING_MAX_RESUME_HOLD),
            "renewal must stop at started_at + 5 minutes"
        );
        // Further Moving at t0 + 295s cannot push past the 5-minute cap.
        assert!(!win.renew_on_moving(t0 + Duration::from_secs(295)));
        assert_eq!(win.deadline(), Some(t0 + HANDOVER_MOVING_MAX_RESUME_HOLD));
    }
}
