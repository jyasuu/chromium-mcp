//! Per-session isolation for the HTTP transport (`--isolate-sessions`).
//!
//! By default every HTTP session shares one browser and one tab (some MCP
//! clients open a new session per call and rely on that). With isolation each
//! MCP session gets its *own* Chrome process, so cookies, tabs, logs, the
//! recorder and the step budget never leak between agents. That costs a Chrome
//! process per session, so three protections come with it:
//!
//! * a cap on concurrent sessions (`--max-sessions`),
//! * an idle reaper that closes a session's Chrome after `--session-idle-secs`
//!   without use (it restarts on the next call) and never while a call runs,
//! * cleanup when a session ends and when the server shuts down.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::browser::BrowserManager;

/// Limits concurrent sessions and remembers their browsers for shutdown.
pub struct SessionSlots {
    max: usize,
    used: AtomicUsize,
    browsers: Mutex<Vec<Weak<BrowserManager>>>,
}

impl SessionSlots {
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max,
            used: AtomicUsize::new(0),
            browsers: Mutex::new(Vec::new()),
        })
    }

    /// Reserve a slot for a new session, or `None` if the cap is reached.
    pub fn try_acquire(self: &Arc<Self>) -> Option<Slot> {
        let mut cur = self.used.load(Ordering::SeqCst);
        loop {
            if cur >= self.max {
                return None;
            }
            match self
                .used
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(Slot { slots: self.clone() }),
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn in_use(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }

    pub fn max(&self) -> usize {
        self.max
    }

    fn register(&self, b: &Arc<BrowserManager>) {
        let mut v = self.browsers.lock().unwrap_or_else(|e| e.into_inner());
        v.retain(|w| w.strong_count() > 0);
        v.push(Arc::downgrade(b));
    }

    /// Close every live session's browser (server shutdown).
    pub async fn close_all(&self) {
        let live: Vec<Arc<BrowserManager>> = self
            .browsers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for b in live {
            let _ = b.close().await;
        }
    }
}

/// A reserved session slot; releasing it frees the capacity.
pub struct Slot {
    slots: Arc<SessionSlots>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.slots.used.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Owned by every clone of a session's server through an `Arc`: when the last
/// one is dropped (the MCP session ended) the browser is closed and the slot
/// freed.
pub struct SessionLease {
    browser: Arc<BrowserManager>,
    _slot: Slot,
}

impl SessionLease {
    pub fn new(slots: &Arc<SessionSlots>, slot: Slot, browser: Arc<BrowserManager>) -> Arc<Self> {
        slots.register(&browser);
        Arc::new(Self {
            browser,
            _slot: slot,
        })
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        let browser = self.browser.clone();
        // Dropping happens outside async context; closing needs the runtime.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = browser.close().await;
            });
        }
    }
}

/// Periodically close `browser` while it is idle. Ends by itself once the
/// session (the last strong reference) is gone.
pub fn spawn_reaper(browser: Weak<BrowserManager>, idle: Duration) {
    if idle.is_zero() {
        return;
    }
    let tick = (idle / 4).clamp(Duration::from_millis(250), Duration::from_secs(30));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(tick).await;
            let Some(b) = browser.upgrade() else { return };
            if b.close_if_idle(idle).await {
                tracing::info!("closed an idle session browser");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_enforce_the_cap_and_release_on_drop() {
        let s = SessionSlots::new(2);
        let a = s.try_acquire().expect("first");
        let _b = s.try_acquire().expect("second");
        assert!(s.try_acquire().is_none(), "third must be refused");
        assert_eq!(s.in_use(), 2);
        drop(a);
        assert_eq!(s.in_use(), 1);
        assert!(s.try_acquire().is_some(), "a freed slot is reusable");
    }

    #[test]
    fn slots_are_race_free() {
        let s = SessionSlots::new(5);
        let held: Vec<Option<Slot>> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..40)
                .map(|_| {
                    let s = s.clone();
                    sc.spawn(move || s.try_acquire())
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(held.iter().filter(|h| h.is_some()).count(), 5);
        assert_eq!(s.in_use(), 5);
        drop(held);
        assert_eq!(s.in_use(), 0);
    }

    #[test]
    fn zero_capacity_refuses_everything() {
        assert!(SessionSlots::new(0).try_acquire().is_none());
    }
}
