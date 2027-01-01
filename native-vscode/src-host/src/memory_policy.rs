//! Pure state machine deciding when an inactive window may lower its
//! WebView2 memory target level. Keeping this independent of Win32/WebView2
//! lets every transition be unit-tested on any platform.

use std::time::{Duration, Instant};

/// Default duration a window must stay unfocused or minimized without exempt
/// activity before switching to `MemoryUsageLevel::Low`.
pub const DEFAULT_IDLE_THRESHOLD: Duration = Duration::from_secs(60);

/// Target WebView2 memory usage level for a native window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryUsageLevel {
    Normal,
    Low,
}

/// Tracks focus, minimization, exemption signals and idle timing for one
/// window to decide when it should transition between `Normal` and `Low`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowMemoryPolicy {
    idle_threshold: Duration,
    focused: bool,
    minimized: bool,
    inactive_since: Option<Instant>,
    has_dirty_documents: bool,
    has_active_terminal: bool,
    current_level: MemoryUsageLevel,
}

impl Default for WindowMemoryPolicy {
    fn default() -> Self {
        Self::new(DEFAULT_IDLE_THRESHOLD)
    }
}

impl WindowMemoryPolicy {
    pub fn new(idle_threshold: Duration) -> Self {
        Self {
            idle_threshold,
            focused: true,
            minimized: false,
            inactive_since: None,
            has_dirty_documents: false,
            has_active_terminal: false,
            current_level: MemoryUsageLevel::Normal,
        }
    }

    pub fn level(&self) -> MemoryUsageLevel {
        self.current_level
    }

    pub fn is_exempt(&self) -> bool {
        self.has_dirty_documents || self.has_active_terminal
    }

    pub fn is_inactive(&self) -> bool {
        !self.focused || self.minimized
    }

    pub fn set_focused(&mut self, focused: bool, now: Instant) -> Option<MemoryUsageLevel> {
        self.focused = focused;
        self.evaluate(now)
    }

    pub fn set_minimized(&mut self, minimized: bool, now: Instant) -> Option<MemoryUsageLevel> {
        self.minimized = minimized;
        self.evaluate(now)
    }

    pub fn set_dirty_documents(&mut self, dirty: bool, now: Instant) -> Option<MemoryUsageLevel> {
        self.has_dirty_documents = dirty;
        self.evaluate(now)
    }

    pub fn set_active_terminal(&mut self, active: bool, now: Instant) -> Option<MemoryUsageLevel> {
        self.has_active_terminal = active;
        self.evaluate(now)
    }

    pub fn poll(&mut self, now: Instant) -> Option<MemoryUsageLevel> {
        self.evaluate(now)
    }

    /// Returns the earliest instant this window can transition to `Low`, or
    /// `None` when it is active, exempt, or already at `Low`.
    pub fn next_transition_at(&self) -> Option<Instant> {
        if self.current_level == MemoryUsageLevel::Low || self.is_exempt() {
            return None;
        }
        self.inactive_since
            .and_then(|since| since.checked_add(self.idle_threshold))
    }

    fn evaluate(&mut self, now: Instant) -> Option<MemoryUsageLevel> {
        if self.is_inactive() {
            self.inactive_since.get_or_insert(now);
        } else {
            self.inactive_since = None;
        }
        let idle_elapsed = self
            .inactive_since
            .is_some_and(|since| now.saturating_duration_since(since) >= self.idle_threshold);
        let target = if self.is_inactive() && !self.is_exempt() && idle_elapsed {
            MemoryUsageLevel::Low
        } else {
            MemoryUsageLevel::Normal
        };
        if target != self.current_level {
            self.current_level = target;
            Some(target)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_at_normal_with_default_threshold() {
        let policy = WindowMemoryPolicy::default();
        assert_eq!(policy.level(), MemoryUsageLevel::Normal);
        assert!(!policy.is_inactive());
        assert!(!policy.is_exempt());
        assert_eq!(policy.next_transition_at(), None);
    }

    #[test]
    fn lowers_only_after_idle_threshold_and_deduplicates_poll() {
        let start = Instant::now();
        let mut policy = WindowMemoryPolicy::new(Duration::from_secs(60));

        assert_eq!(policy.set_focused(false, start), None);
        assert_eq!(policy.level(), MemoryUsageLevel::Normal);
        assert_eq!(
            policy.next_transition_at(),
            Some(start + Duration::from_secs(60))
        );

        assert_eq!(policy.poll(start + Duration::from_secs(59)), None);
        assert_eq!(policy.level(), MemoryUsageLevel::Normal);

        assert_eq!(
            policy.poll(start + Duration::from_secs(60)),
            Some(MemoryUsageLevel::Low)
        );
        assert_eq!(policy.level(), MemoryUsageLevel::Low);
        assert_eq!(policy.next_transition_at(), None);

        assert_eq!(policy.poll(start + Duration::from_secs(120)), None);
        assert_eq!(policy.level(), MemoryUsageLevel::Low);
    }

    #[test]
    fn refocusing_restores_normal_and_resets_idle_timer() {
        let start = Instant::now();
        let mut policy = WindowMemoryPolicy::new(Duration::from_secs(60));

        policy.set_focused(false, start);
        assert_eq!(
            policy.poll(start + Duration::from_secs(60)),
            Some(MemoryUsageLevel::Low)
        );

        let refocus = start + Duration::from_secs(90);
        assert_eq!(
            policy.set_focused(true, refocus),
            Some(MemoryUsageLevel::Normal)
        );
        assert_eq!(policy.next_transition_at(), None);

        let second_blur = refocus + Duration::from_secs(5);
        assert_eq!(policy.set_focused(false, second_blur), None);
        assert_eq!(policy.poll(second_blur + Duration::from_secs(59)), None);
        assert_eq!(
            policy.poll(second_blur + Duration::from_secs(60)),
            Some(MemoryUsageLevel::Low)
        );
    }

    #[test]
    fn minimizing_triggers_idle_countdown_even_if_focused() {
        let start = Instant::now();
        let mut policy = WindowMemoryPolicy::new(Duration::from_secs(30));

        assert_eq!(policy.set_minimized(true, start), None);
        assert!(policy.is_inactive());
        assert_eq!(
            policy.poll(start + Duration::from_secs(30)),
            Some(MemoryUsageLevel::Low)
        );

        assert_eq!(
            policy.set_minimized(false, start + Duration::from_secs(40)),
            Some(MemoryUsageLevel::Normal)
        );
    }

    #[test]
    fn dirty_documents_exempt_and_restore_normal_immediately() {
        let start = Instant::now();
        let mut policy = WindowMemoryPolicy::new(Duration::from_secs(60));

        policy.set_dirty_documents(true, start);
        assert_eq!(policy.set_focused(false, start), None);
        assert_eq!(policy.next_transition_at(), None);
        assert_eq!(policy.poll(start + Duration::from_secs(120)), None);
        assert_eq!(policy.level(), MemoryUsageLevel::Normal);

        assert_eq!(
            policy.set_dirty_documents(false, start + Duration::from_secs(121)),
            Some(MemoryUsageLevel::Low)
        );
        assert_eq!(
            policy.set_dirty_documents(true, start + Duration::from_secs(122)),
            Some(MemoryUsageLevel::Normal)
        );
    }

    #[test]
    fn active_terminal_exempts_and_restores_normal_immediately() {
        let start = Instant::now();
        let mut policy = WindowMemoryPolicy::new(Duration::from_secs(60));

        policy.set_active_terminal(true, start);
        assert_eq!(policy.set_minimized(true, start), None);
        assert_eq!(policy.next_transition_at(), None);
        assert_eq!(policy.poll(start + Duration::from_secs(120)), None);
        assert_eq!(policy.level(), MemoryUsageLevel::Normal);

        assert_eq!(
            policy.set_active_terminal(false, start + Duration::from_secs(121)),
            Some(MemoryUsageLevel::Low)
        );
        assert_eq!(
            policy.set_active_terminal(true, start + Duration::from_secs(122)),
            Some(MemoryUsageLevel::Normal)
        );
    }

    #[test]
    fn zero_threshold_transitions_immediately_on_blur() {
        let start = Instant::now();
        let mut policy = WindowMemoryPolicy::new(Duration::ZERO);

        assert_eq!(
            policy.set_focused(false, start),
            Some(MemoryUsageLevel::Low)
        );
        assert_eq!(
            policy.set_focused(true, start),
            Some(MemoryUsageLevel::Normal)
        );
    }
}
