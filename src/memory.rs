//! Gives memory the desktop app no longer needs back to the system.
//!
//! Pictures of remote screens are many big buffers made and dropped on
//! several threads. glibc keeps what they used in its own pools, so after a
//! connection closed the app stayed at its largest size for good (measured:
//! 260 MB with 25 MB in use). [`release`] hands the free part back;
//! [`Releaser`] decides when. Windows frees such buffers by itself.

use std::time::{Duration, Instant};

/// After the last connection closed or the window was hidden: time for the
/// session's threads and pictures to go first.
pub const SETTLE: Duration = Duration::from_secs(3);
/// While hidden in the tray (the computer list is still refreshed).
pub const HIDDEN_EVERY: Duration = Duration::from_secs(600);

/// When to call [`release`]: never while a connection is open, so a live
/// screen is not disturbed.
#[derive(Default)]
pub struct Releaser {
    sessions: usize,
    hidden: bool,
    due: Option<Instant>,
}

impl Releaser {
    /// Called every frame; true = release now.
    pub fn step(&mut self, sessions: usize, hidden: bool, now: Instant) -> bool {
        if sessions < self.sessions || (hidden && !self.hidden) {
            self.due = Some(now + SETTLE);
        }
        self.sessions = sessions;
        self.hidden = hidden;
        if sessions > 0 || self.due.is_none_or(|t| now < t) {
            return false;
        }
        self.due = hidden.then(|| now + HIDDEN_EVERY);
        true
    }

    /// How long until [`Self::step`] has something to do (None: nothing planned).
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.due
            .filter(|_| self.sessions == 0)
            .map(|t| t.saturating_duration_since(now))
    }
}

/// Hands free memory back to the system. Takes a few milliseconds: call it
/// off the UI thread.
pub fn release() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: no arguments to get wrong; glibc locks its own pools.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn released_once_after_the_last_connection_closed() {
        let t = Instant::now();
        let mut r = Releaser::default();
        assert!(!r.step(0, false, t));
        assert_eq!(r.wait(t), None);
        assert!(!r.step(2, false, t));
        // One of two closed: the other one is still live.
        assert!(!r.step(1, false, t));
        assert!(!r.step(1, false, t + SETTLE * 2));
        assert_eq!(r.wait(t), None);
        let closed = t + SETTLE * 3;
        assert!(!r.step(0, false, closed));
        assert_eq!(r.wait(closed), Some(SETTLE));
        assert!(!r.step(0, false, closed + SETTLE - MS));
        assert!(r.step(0, false, closed + SETTLE));
        assert!(!r.step(0, false, closed + HIDDEN_EVERY * 2));
        assert_eq!(r.wait(closed), None);
    }

    #[test]
    fn released_again_and_again_while_hidden() {
        let t = Instant::now();
        let mut r = Releaser::default();
        assert!(!r.step(0, true, t));
        let first = t + SETTLE;
        assert!(r.step(0, true, first));
        assert_eq!(r.wait(first), Some(HIDDEN_EVERY));
        assert!(!r.step(0, true, first + HIDDEN_EVERY - MS));
        assert!(r.step(0, true, first + HIDDEN_EVERY));
    }

    #[test]
    fn hiding_with_a_connection_open_waits_for_its_end() {
        let t = Instant::now();
        let mut r = Releaser::default();
        assert!(!r.step(1, true, t));
        assert!(!r.step(1, true, t + HIDDEN_EVERY));
        let closed = t + HIDDEN_EVERY * 2;
        assert!(!r.step(0, true, closed));
        assert!(r.step(0, true, closed + SETTLE));
    }
}
