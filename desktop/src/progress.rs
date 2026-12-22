use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ProgressState {
    pub active: bool,
    pub operation: String, // "upload" | "delete" | "download" | "inspect" | ""
    pub title: String,
    pub current_item: String,
    pub completed: usize,
    pub total: usize,
    pub percent: u8,
    pub indeterminate: bool,
    pub cancelling: bool,
}

impl Default for ProgressState {
    fn default() -> Self {
        Self {
            active: false,
            operation: String::new(),
            title: String::new(),
            current_item: String::new(),
            completed: 0,
            total: 0,
            percent: 0,
            indeterminate: false,
            cancelling: false,
        }
    }
}

pub struct ProgressTracker {
    state: Mutex<ProgressState>,
    cancelled: AtomicBool,
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ProgressState::default()),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn snapshot(&self) -> ProgressState {
        self.state.lock().unwrap().clone()
    }

    pub fn start(&self, operation: &str, title: impl Into<String>, total: usize) {
        self.cancelled.store(false, Ordering::SeqCst);
        let mut s = self.state.lock().unwrap();
        s.active = true;
        s.operation = operation.to_string();
        s.title = title.into();
        s.current_item.clear();
        s.completed = 0;
        s.total = total;
        s.percent = if total > 0 { 5 } else { 0 };
        s.indeterminate = total == 0;
        s.cancelling = false;
    }

    pub fn step(&self, completed: usize, total: usize, current_item: impl Into<String>) {
        let mut s = self.state.lock().unwrap();
        s.active = true;
        s.completed = completed;
        s.total = total;
        s.current_item = current_item.into();
        s.indeterminate = total == 0;
        if total > 0 {
            let pct = ((completed as f64 / total as f64) * 100.0).round() as u8;
            s.percent = pct.clamp(5, 100);
        } else {
            s.percent = 0;
        }
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut s = self.state.lock().unwrap();
        if s.active {
            s.cancelling = true;
            s.current_item = "Cancelling & rolling back...".to_string();
            s.indeterminate = true;
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn set_rollback_status(&self, msg: impl Into<String>) {
        let mut s = self.state.lock().unwrap();
        s.active = true;
        s.cancelling = true;
        s.indeterminate = true;
        s.current_item = msg.into();
    }

    /// Sleep in small chunks so cancellation interrupts backoff immediately.
    /// Returns `true` if cancelled during sleep.
    pub fn sleep_cancelable(&self, secs: u64) -> bool {
        let total_ms = secs.saturating_mul(1000);
        let mut elapsed = 0u64;
        while elapsed < total_ms {
            if self.is_cancelled() {
                return true;
            }
            let chunk = (total_ms - elapsed).min(150);
            std::thread::sleep(Duration::from_millis(chunk));
            elapsed += chunk;
        }
        self.is_cancelled()
    }

    pub fn finish(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
        let mut s = self.state.lock().unwrap();
        *s = ProgressState::default();
    }
}

/// RAII guard that guarantees progress is cleared even on early error returns.
pub struct ProgressGuard<'a> {
    tracker: &'a ProgressTracker,
}

impl<'a> ProgressGuard<'a> {
    pub fn start(
        tracker: &'a ProgressTracker,
        operation: &str,
        title: impl Into<String>,
        total: usize,
    ) -> Self {
        tracker.start(operation, title, total);
        Self { tracker }
    }
}

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        self.tracker.finish();
    }
}
