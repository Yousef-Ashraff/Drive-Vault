use serde::Serialize;
use std::sync::Mutex;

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
        }
    }
}

pub struct ProgressTracker {
    state: Mutex<ProgressState>,
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ProgressState::default()),
        }
    }

    pub fn snapshot(&self) -> ProgressState {
        self.state.lock().unwrap().clone()
    }

    pub fn start(&self, operation: &str, title: impl Into<String>, total: usize) {
        let mut s = self.state.lock().unwrap();
        s.active = true;
        s.operation = operation.to_string();
        s.title = title.into();
        s.current_item.clear();
        s.completed = 0;
        s.total = total;
        s.percent = if total > 0 { 5 } else { 0 };
        s.indeterminate = total == 0;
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

    pub fn finish(&self) {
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
