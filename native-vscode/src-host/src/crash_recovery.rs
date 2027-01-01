//! Pure state machine classifying WebView2 process failures and deciding
//! graded recovery actions with sliding-window circuit breaking. Keeping this
//! independent of Win32/WebView2 lets every transition be unit-tested on any
//! platform.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Default sliding time window in which automatic recoveries are counted.
pub const DEFAULT_RECOVERY_WINDOW: Duration = Duration::from_secs(60);

/// Default maximum number of automatic recoveries permitted inside
/// `DEFAULT_RECOVERY_WINDOW` before opening the circuit breaker.
pub const DEFAULT_MAX_RECOVERIES: usize = 3;

/// Default number of consecutive unresponsive signals required before warning.
pub const DEFAULT_UNRESPONSIVE_THRESHOLD: usize = 2;

/// Normalized WebView2 process failure categories consumed by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessFailureKind {
    BrowserProcessExited,
    RenderProcessExited,
    RenderProcessUnresponsive,
    GpuOrUtilityProcessExited,
    Other,
}

impl ProcessFailureKind {
    /// Parses a process failure label produced by the WebView2 event handler.
    pub fn from_label(label: &str) -> Self {
        match label {
            "browser-process-exited" => Self::BrowserProcessExited,
            "render-process-exited" => Self::RenderProcessExited,
            "render-process-unresponsive" => Self::RenderProcessUnresponsive,
            "gpu-or-utility-process-exited" => Self::GpuOrUtilityProcessExited,
            _ => Self::Other,
        }
    }

    /// Human-readable label suitable for host logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::BrowserProcessExited => "browser-process-exited",
            Self::RenderProcessExited => "render-process-exited",
            Self::RenderProcessUnresponsive => "render-process-unresponsive",
            Self::GpuOrUtilityProcessExited => "gpu-or-utility-process-exited",
            Self::Other => "other",
        }
    }
}

/// Recovery decision produced by `CrashRecoveryPolicy::record_failure`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    ReloadWebView,
    LogSilently,
    WarnUnresponsive,
    RecreateWebView,
    CircuitOpen,
}

/// Per-window crash recovery policy with sliding-window rate limiting and
/// consecutive unresponsive thresholding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashRecoveryPolicy {
    window: Duration,
    max_recoveries: usize,
    unresponsive_threshold: usize,
    recovery_timestamps: VecDeque<Instant>,
    consecutive_unresponsive: usize,
    circuit_open: bool,
}

impl Default for CrashRecoveryPolicy {
    fn default() -> Self {
        Self::new(
            DEFAULT_RECOVERY_WINDOW,
            DEFAULT_MAX_RECOVERIES,
            DEFAULT_UNRESPONSIVE_THRESHOLD,
        )
    }
}

impl CrashRecoveryPolicy {
    pub fn new(window: Duration, max_recoveries: usize, unresponsive_threshold: usize) -> Self {
        Self {
            window,
            max_recoveries,
            unresponsive_threshold: unresponsive_threshold.max(1),
            recovery_timestamps: VecDeque::new(),
            consecutive_unresponsive: 0,
            circuit_open: false,
        }
    }

    pub fn is_circuit_open(&self) -> bool {
        self.circuit_open
    }

    pub fn recent_recovery_count(&self, now: Instant) -> usize {
        self.recovery_timestamps
            .iter()
            .filter(|&&ts| now.saturating_duration_since(ts) < self.window)
            .count()
    }

    pub fn consecutive_unresponsive(&self) -> usize {
        self.consecutive_unresponsive
    }

    /// Resets failure counters and closes the circuit once the window has
    /// returned to a stable state.
    pub fn mark_stable(&mut self, _now: Instant) {
        self.recovery_timestamps.clear();
        self.consecutive_unresponsive = 0;
        self.circuit_open = false;
    }

    /// Records a process failure event at `now` and returns the action the host
    /// should perform.
    pub fn record_failure(&mut self, kind: ProcessFailureKind, now: Instant) -> RecoveryAction {
        self.prune_expired(now);
        match kind {
            ProcessFailureKind::GpuOrUtilityProcessExited | ProcessFailureKind::Other => {
                RecoveryAction::LogSilently
            }
            ProcessFailureKind::RenderProcessUnresponsive => {
                self.consecutive_unresponsive = self.consecutive_unresponsive.saturating_add(1);
                if self.consecutive_unresponsive >= self.unresponsive_threshold {
                    RecoveryAction::WarnUnresponsive
                } else {
                    RecoveryAction::LogSilently
                }
            }
            ProcessFailureKind::RenderProcessExited => {
                self.consecutive_unresponsive = 0;
                self.try_recover(now, RecoveryAction::ReloadWebView)
            }
            ProcessFailureKind::BrowserProcessExited => {
                self.consecutive_unresponsive = 0;
                self.try_recover(now, RecoveryAction::RecreateWebView)
            }
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        while let Some(&oldest) = self.recovery_timestamps.front() {
            if now.saturating_duration_since(oldest) >= self.window {
                self.recovery_timestamps.pop_front();
            } else {
                break;
            }
        }
        if self.recovery_timestamps.len() < self.max_recoveries {
            self.circuit_open = false;
        }
    }

    fn try_recover(&mut self, now: Instant, action: RecoveryAction) -> RecoveryAction {
        if self.recovery_timestamps.len() >= self.max_recoveries {
            self.circuit_open = true;
            return RecoveryAction::CircuitOpen;
        }
        self.recovery_timestamps.push_back(now);
        self.circuit_open = false;
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_start_closed_with_zero_counts() {
        let now = Instant::now();
        let policy = CrashRecoveryPolicy::default();
        assert!(!policy.is_circuit_open());
        assert_eq!(policy.recent_recovery_count(now), 0);
        assert_eq!(policy.consecutive_unresponsive(), 0);
    }

    #[test]
    fn render_exit_reloads_until_budget_exhausted_then_opens_circuit() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 3, 2);

        assert_eq!(
            policy.record_failure(ProcessFailureKind::RenderProcessExited, start),
            RecoveryAction::ReloadWebView
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(10),
            ),
            RecoveryAction::ReloadWebView
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(20),
            ),
            RecoveryAction::ReloadWebView
        );
        assert!(!policy.is_circuit_open());

        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(30),
            ),
            RecoveryAction::CircuitOpen
        );
        assert!(policy.is_circuit_open());
        assert_eq!(
            policy.recent_recovery_count(start + Duration::from_secs(30)),
            3
        );
    }

    #[test]
    fn browser_exit_recreates_and_shares_sliding_window_budget() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 3, 2);

        assert_eq!(
            policy.record_failure(ProcessFailureKind::BrowserProcessExited, start),
            RecoveryAction::RecreateWebView
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(5),
            ),
            RecoveryAction::ReloadWebView
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::BrowserProcessExited,
                start + Duration::from_secs(15),
            ),
            RecoveryAction::RecreateWebView
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::BrowserProcessExited,
                start + Duration::from_secs(25),
            ),
            RecoveryAction::CircuitOpen
        );
        assert!(policy.is_circuit_open());
    }

    #[test]
    fn gpu_utility_and_other_log_silently_without_consuming_budget() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 1, 1);

        assert_eq!(
            policy.record_failure(ProcessFailureKind::GpuOrUtilityProcessExited, start),
            RecoveryAction::LogSilently
        );
        assert_eq!(
            policy.record_failure(ProcessFailureKind::Other, start + Duration::from_secs(1)),
            RecoveryAction::LogSilently
        );
        assert_eq!(
            policy.recent_recovery_count(start + Duration::from_secs(1)),
            0
        );
        assert!(!policy.is_circuit_open());
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(2),
            ),
            RecoveryAction::ReloadWebView
        );
    }

    #[test]
    fn unresponsive_warns_only_after_consecutive_threshold() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 3, 2);

        assert_eq!(
            policy.record_failure(ProcessFailureKind::RenderProcessUnresponsive, start),
            RecoveryAction::LogSilently
        );
        assert_eq!(policy.consecutive_unresponsive(), 1);

        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessUnresponsive,
                start + Duration::from_secs(5),
            ),
            RecoveryAction::WarnUnresponsive
        );
        assert_eq!(policy.consecutive_unresponsive(), 2);

        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(6),
            ),
            RecoveryAction::ReloadWebView
        );
        assert_eq!(policy.consecutive_unresponsive(), 0);
    }

    #[test]
    fn sliding_window_expiration_restores_recovery_budget() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 3, 2);

        policy.record_failure(ProcessFailureKind::RenderProcessExited, start);
        policy.record_failure(
            ProcessFailureKind::RenderProcessExited,
            start + Duration::from_secs(10),
        );
        policy.record_failure(
            ProcessFailureKind::RenderProcessExited,
            start + Duration::from_secs(20),
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(59),
            ),
            RecoveryAction::CircuitOpen
        );
        assert!(policy.is_circuit_open());

        let after_window = start + Duration::from_secs(60);
        assert_eq!(policy.recent_recovery_count(after_window), 2);
        assert_eq!(
            policy.record_failure(ProcessFailureKind::RenderProcessExited, after_window),
            RecoveryAction::ReloadWebView
        );
        assert!(!policy.is_circuit_open());
        assert_eq!(policy.recent_recovery_count(after_window), 3);
    }

    #[test]
    fn mark_stable_clears_counts_and_closes_circuit() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 2, 1);

        policy.record_failure(ProcessFailureKind::RenderProcessUnresponsive, start);
        policy.record_failure(ProcessFailureKind::RenderProcessExited, start);
        policy.record_failure(
            ProcessFailureKind::BrowserProcessExited,
            start + Duration::from_secs(1),
        );
        assert_eq!(
            policy.record_failure(
                ProcessFailureKind::RenderProcessExited,
                start + Duration::from_secs(2),
            ),
            RecoveryAction::CircuitOpen
        );
        assert!(policy.is_circuit_open());

        let stable_at = start + Duration::from_secs(5);
        policy.mark_stable(stable_at);
        assert!(!policy.is_circuit_open());
        assert_eq!(policy.recent_recovery_count(stable_at), 0);
        assert_eq!(policy.consecutive_unresponsive(), 0);
        assert_eq!(
            policy.record_failure(ProcessFailureKind::RenderProcessExited, stable_at),
            RecoveryAction::ReloadWebView
        );
    }

    #[test]
    fn zero_max_recoveries_always_opens_circuit_for_exits() {
        let start = Instant::now();
        let mut policy = CrashRecoveryPolicy::new(Duration::from_secs(60), 0, 1);

        assert_eq!(
            policy.record_failure(ProcessFailureKind::RenderProcessExited, start),
            RecoveryAction::CircuitOpen
        );
        assert!(policy.is_circuit_open());
        assert_eq!(
            policy.record_failure(ProcessFailureKind::BrowserProcessExited, start),
            RecoveryAction::CircuitOpen
        );
        assert_eq!(
            policy.record_failure(ProcessFailureKind::GpuOrUtilityProcessExited, start),
            RecoveryAction::LogSilently
        );
    }

    #[test]
    fn failure_kind_labels_are_stable() {
        assert_eq!(
            ProcessFailureKind::BrowserProcessExited.label(),
            "browser-process-exited"
        );
        assert_eq!(
            ProcessFailureKind::RenderProcessExited.label(),
            "render-process-exited"
        );
        assert_eq!(
            ProcessFailureKind::RenderProcessUnresponsive.label(),
            "render-process-unresponsive"
        );
        assert_eq!(
            ProcessFailureKind::GpuOrUtilityProcessExited.label(),
            "gpu-or-utility-process-exited"
        );
        assert_eq!(ProcessFailureKind::Other.label(), "other");
    }
}
