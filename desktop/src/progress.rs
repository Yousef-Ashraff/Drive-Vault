use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ProgressState {
    pub task_id: String,
    pub active: bool,
    pub operation: String, // "upload" | "delete" | "download" | "inspect" | "migrate" | ""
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
            task_id: String::new(),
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

#[derive(Debug, Clone, Serialize)]
pub struct FinishedTaskItem {
    pub task_id: String,
    pub operation: String,
    pub title: String,
    pub status: String, // "completed" | "failed" | "cancelled"
    pub message: String,
    pub finished_at: String,
}

pub struct ProgressTracker {
    id: String,
    state: Mutex<ProgressState>,
    cancelled: AtomicBool,
    manager: Option<Arc<TaskManagerInner>>,
}

struct TaskManagerInner {
    tasks: Mutex<HashMap<String, Arc<ProgressTracker>>>,
    recent: Mutex<Vec<FinishedTaskItem>>,
    active_heavy: Mutex<usize>,
}

const MAX_CONCURRENT_HEAVY: usize = 3;
const MAX_RECENT_TASKS: usize = 15;

impl ProgressTracker {
    pub fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            state: Mutex::new(ProgressState::default()),
            cancelled: AtomicBool::new(false),
            manager: None,
        }
    }

    pub fn task_id(&self) -> &str {
        &self.id
    }

    pub fn snapshot(&self) -> ProgressState {
        self.state.lock().unwrap().clone()
    }

    pub fn start(&self, operation: &str, title: impl Into<String>, total: usize) {
        self.cancelled.store(false, Ordering::SeqCst);
        let mut s = self.state.lock().unwrap();
        s.task_id = self.id.clone();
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
        s.task_id = self.id.clone();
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
        s.task_id = self.id.clone();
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
        self.finish_with_outcome("completed", "");
    }

    pub fn finish_with_outcome(&self, status: &str, message: &str) {
        self.cancelled.store(false, Ordering::SeqCst);
        let prev = {
            let mut s = self.state.lock().unwrap();
            let p = s.clone();
            *s = ProgressState::default();
            p
        };
        if let Some(ref mgr) = self.manager {
            mgr.tasks.lock().unwrap().remove(&self.id);
            if prev.active && !prev.title.is_empty() {
                let mut rec = mgr.recent.lock().unwrap();
                rec.insert(
                    0,
                    FinishedTaskItem {
                        task_id: self.id.clone(),
                        operation: prev.operation,
                        title: prev.title,
                        status: status.to_string(),
                        message: message.to_string(),
                        finished_at: chrono::Utc::now().to_rfc3339(),
                    },
                );
                if rec.len() > MAX_RECENT_TASKS {
                    rec.truncate(MAX_RECENT_TASKS);
                }
            }
        }
    }
}

/// RAII guard that limits concurrent heavy transfers (max 3) to avoid bandwidth saturation / 429s.
pub struct HeavyTransferSlot {
    inner: Arc<TaskManagerInner>,
}

impl Drop for HeavyTransferSlot {
    fn drop(&mut self) {
        let mut g = self.inner.active_heavy.lock().unwrap();
        if *g > 0 {
            *g -= 1;
        }
    }
}

/// Manages multiple concurrent, independently cancelable background tasks.
#[derive(Clone)]
pub struct TaskManager {
    inner: Arc<TaskManagerInner>,
}

impl TaskManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TaskManagerInner {
                tasks: Mutex::new(HashMap::new()),
                recent: Mutex::new(Vec::new()),
                active_heavy: Mutex::new(0),
            }),
        }
    }

    /// Wait (cancelably) until a heavy transfer slot is available.
    pub fn acquire_heavy_slot(&self, tracker: &ProgressTracker) -> Option<HeavyTransferSlot> {
        loop {
            if tracker.is_cancelled() {
                return None;
            }
            {
                let mut g = self.inner.active_heavy.lock().unwrap();
                if *g < MAX_CONCURRENT_HEAVY {
                    *g += 1;
                    return Some(HeavyTransferSlot {
                        inner: Arc::clone(&self.inner),
                    });
                }
            }
            tracker.set_rollback_status("Queued — waiting for another transfer slot...");
            // Restore cancelling=false while queued so Cancel stays clickable
            {
                let mut s = tracker.state.lock().unwrap();
                s.cancelling = false;
                s.indeterminate = true;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn recent_snapshots(&self) -> Vec<FinishedTaskItem> {
        self.inner.recent.lock().unwrap().clone()
    }

    pub fn dismiss_recent(&self, task_id: &str) {
        let mut rec = self.inner.recent.lock().unwrap();
        rec.retain(|r| r.task_id != task_id);
    }

    pub fn clear_recent(&self) {
        self.inner.recent.lock().unwrap().clear();
    }

    /// Create and register a new independent task tracker.
    /// The task automatically unregisters itself when `finish()` or `ProgressGuard` drops.
    pub fn spawn_task(
        &self,
        operation: &str,
        title: impl Into<String>,
        total: usize,
    ) -> Arc<ProgressTracker> {
        let id = uuid::Uuid::new_v4().to_string();
        let tracker = Arc::new(ProgressTracker {
            id: id.clone(),
            state: Mutex::new(ProgressState::default()),
            cancelled: AtomicBool::new(false),
            manager: Some(Arc::clone(&self.inner)),
        });
        tracker.start(operation, title, total);
        self.inner
            .tasks
            .lock()
            .unwrap()
            .insert(id, Arc::clone(&tracker));
        tracker
    }

    pub fn active_snapshots(&self) -> Vec<ProgressState> {
        let guard = self.inner.tasks.lock().unwrap();
        let mut list: Vec<ProgressState> = guard
            .values()
            .map(|t| t.snapshot())
            .filter(|s| s.active)
            .collect();
        list.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        list
    }

    pub fn has_active(&self) -> bool {
        let guard = self.inner.tasks.lock().unwrap();
        guard.values().any(|t| t.snapshot().active)
    }

    pub fn cancel_task(&self, task_id: &str) -> bool {
        let target = {
            let guard = self.inner.tasks.lock().unwrap();
            guard.get(task_id).cloned()
        };
        if let Some(t) = target {
            t.request_cancel();
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        let list: Vec<Arc<ProgressTracker>> = self
            .inner
            .tasks
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for t in list {
            t.request_cancel();
        }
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

/// RAII guard for an owned `Arc<ProgressTracker>` returned by `TaskManager::spawn_task`.
pub struct OwnedTaskGuard {
    pub tracker: Arc<ProgressTracker>,
}

impl OwnedTaskGuard {
    pub fn new(tracker: Arc<ProgressTracker>) -> Self {
        Self { tracker }
    }
}

impl Drop for OwnedTaskGuard {
    fn drop(&mut self) {
        self.tracker.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_manager_runs_and_cancels_tasks_independently() {
        let tm = TaskManager::new();
        let t1 = tm.spawn_task("upload", "Upload A", 10);
        let t2 = tm.spawn_task("delete", "Delete B", 5);
        assert!(tm.has_active());
        assert_eq!(tm.active_snapshots().len(), 2);

        // Cancelling t1 must NOT cancel t2
        assert!(tm.cancel_task(t1.task_id()));
        assert!(t1.is_cancelled());
        assert!(!t2.is_cancelled());

        t1.finish();
        assert_eq!(tm.active_snapshots().len(), 1);
        t2.finish();
        assert!(!tm.has_active());
    }
}
