use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ProgressState {
    pub task_id: String,
    pub user_id: String,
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
            user_id: String::new(),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishedTaskItem {
    pub task_id: String,
    #[serde(default)]
    pub user_id: String,
    pub operation: String,
    pub title: String,
    pub status: String, // "completed" | "failed" | "cancelled" | "paused"
    pub message: String,
    pub finished_at: String,
}

pub struct ProgressTracker {
    id: String,
    user_id: Mutex<String>,
    state: Mutex<ProgressState>,
    cancelled: AtomicBool,
    paused: AtomicBool,
    manager: Option<Arc<TaskManagerInner>>,
}

struct TaskManagerInner {
    tasks: Mutex<HashMap<String, Arc<ProgressTracker>>>,
    recent: Mutex<Vec<FinishedTaskItem>>,
    active_heavy: Mutex<usize>,
    persist_dir: Option<PathBuf>,
}

const MAX_CONCURRENT_HEAVY: usize = 3;
const MAX_RECENT_TASKS: usize = 20;

fn sanitize_uid_key(uid: &str) -> String {
    let s: String = uid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if s.is_empty() {
        "default".to_string()
    } else {
        s
    }
}

fn load_recent_file(dir: &Path, user_id: &str) -> Vec<FinishedTaskItem> {
    let p = dir.join(format!("recent_tasks_{}.json", sanitize_uid_key(user_id)));
    let Ok(bytes) = std::fs::read(&p) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_recent_file(dir: &Path, user_id: &str, items: &[FinishedTaskItem]) {
    let _ = std::fs::create_dir_all(dir);
    let p = dir.join(format!("recent_tasks_{}.json", sanitize_uid_key(user_id)));
    if let Ok(bytes) = serde_json::to_vec(items) {
        let _ = std::fs::write(&p, bytes);
    }
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: Mutex::new(String::new()),
            state: Mutex::new(ProgressState::default()),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            manager: None,
        }
    }

    pub fn owner_user_id(&self) -> String {
        self.user_id.lock().unwrap().clone()
    }

    pub fn task_id(&self) -> &str {
        &self.id
    }

    pub fn snapshot(&self) -> ProgressState {
        self.state.lock().unwrap().clone()
    }

    pub fn start(&self, operation: &str, title: impl Into<String>, total: usize) {
        self.cancelled.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        let uid = self.owner_user_id();
        let mut s = self.state.lock().unwrap();
        s.task_id = self.id.clone();
        s.user_id = uid;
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

    pub fn request_pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.cancelled.store(true, Ordering::SeqCst);
        let mut s = self.state.lock().unwrap();
        if s.active {
            s.cancelling = true;
            s.current_item = "Pausing on sign out...".to_string();
            s.indeterminate = true;
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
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
        let was_paused = self.paused.load(Ordering::SeqCst);
        self.cancelled.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        let uid = self.owner_user_id();
        let prev = {
            let mut s = self.state.lock().unwrap();
            let p = s.clone();
            *s = ProgressState::default();
            p
        };
        let final_status = if was_paused { "paused" } else { status };
        let final_msg = if was_paused {
            "Paused on sign out — sign back in to resume."
        } else {
            message
        };
        if let Some(ref mgr) = self.manager {
            mgr.tasks.lock().unwrap().remove(&self.id);
            if prev.active && !prev.title.is_empty() {
                let item = FinishedTaskItem {
                    task_id: self.id.clone(),
                    user_id: uid.clone(),
                    operation: prev.operation,
                    title: prev.title,
                    status: final_status.to_string(),
                    message: final_msg.to_string(),
                    finished_at: chrono::Utc::now().to_rfc3339(),
                };
                if let Some(ref dir) = mgr.persist_dir {
                    if !uid.is_empty() {
                        let mut persisted = load_recent_file(dir, &uid);
                        persisted.retain(|r| r.task_id != item.task_id);
                        persisted.insert(0, item.clone());
                        if persisted.len() > MAX_RECENT_TASKS {
                            persisted.truncate(MAX_RECENT_TASKS);
                        }
                        save_recent_file(dir, &uid, &persisted);
                    }
                }
                let mut rec = mgr.recent.lock().unwrap();
                rec.retain(|r| r.task_id != item.task_id);
                rec.insert(0, item);
                if rec.len() > MAX_RECENT_TASKS * 4 {
                    rec.truncate(MAX_RECENT_TASKS * 4);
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
                persist_dir: None,
            }),
        }
    }

    pub fn with_persistence_dir(dir: &Path) -> Self {
        let _ = std::fs::create_dir_all(dir);
        Self {
            inner: Arc::new(TaskManagerInner {
                tasks: Mutex::new(HashMap::new()),
                recent: Mutex::new(Vec::new()),
                active_heavy: Mutex::new(0),
                persist_dir: Some(dir.to_path_buf()),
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

    pub fn recent_snapshots_for_user(&self, user_id: &str) -> Vec<FinishedTaskItem> {
        if let Some(ref dir) = self.inner.persist_dir {
            if !user_id.is_empty() {
                return load_recent_file(dir, user_id);
            }
        }
        self.inner
            .recent
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.user_id == user_id)
            .cloned()
            .collect()
    }

    pub fn dismiss_recent_for_user(&self, user_id: &str, task_id: &str) {
        self.inner.recent.lock().unwrap().retain(|r| r.task_id != task_id);
        if let Some(ref dir) = self.inner.persist_dir {
            if !user_id.is_empty() {
                let mut list = load_recent_file(dir, user_id);
                list.retain(|r| r.task_id != task_id);
                save_recent_file(dir, user_id, &list);
            }
        }
    }

    pub fn clear_recent_for_user(&self, user_id: &str) {
        self.inner
            .recent
            .lock()
            .unwrap()
            .retain(|r| r.user_id != user_id);
        if let Some(ref dir) = self.inner.persist_dir {
            if !user_id.is_empty() {
                save_recent_file(dir, user_id, &[]);
            }
        }
    }

    /// Auto-clear any stale "paused" badge for the same user & operation when the user resumes it.
    pub fn clear_paused_for_user(&self, user_id: &str, operation: &str) {
        self.inner
            .recent
            .lock()
            .unwrap()
            .retain(|r| !(r.user_id == user_id && r.operation == operation && r.status == "paused"));
        if let Some(ref dir) = self.inner.persist_dir {
            if !user_id.is_empty() {
                let mut list = load_recent_file(dir, user_id);
                let prev_len = list.len();
                list.retain(|r| !(r.operation == operation && r.status == "paused"));
                if list.len() != prev_len {
                    save_recent_file(dir, user_id, &list);
                }
            }
        }
    }

    pub fn spawn_task(
        &self,
        operation: &str,
        title: impl Into<String>,
        total: usize,
    ) -> Arc<ProgressTracker> {
        self.spawn_task_for_user("", operation, title, total)
    }

    /// Create and register a new independent task tracker scoped to a specific user account.
    pub fn spawn_task_for_user(
        &self,
        user_id: &str,
        operation: &str,
        title: impl Into<String>,
        total: usize,
    ) -> Arc<ProgressTracker> {
        let id = uuid::Uuid::new_v4().to_string();
        let tracker = Arc::new(ProgressTracker {
            id: id.clone(),
            user_id: Mutex::new(user_id.to_string()),
            state: Mutex::new(ProgressState::default()),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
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

    pub fn active_snapshots_for_user(&self, user_id: &str) -> Vec<ProgressState> {
        let guard = self.inner.tasks.lock().unwrap();
        let mut list: Vec<ProgressState> = guard
            .values()
            .map(|t| t.snapshot())
            .filter(|s| s.active && (s.user_id == user_id || s.user_id.is_empty()))
            .collect();
        list.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        list
    }

    /// Pause all active tasks owned by a specific user (used on Sign Out so resume queues stay intact).
    pub fn pause_user(&self, user_id: &str) -> usize {
        let list: Vec<Arc<ProgressTracker>> = self
            .inner
            .tasks
            .lock()
            .unwrap()
            .values()
            .filter(|t| {
                let uid = t.owner_user_id();
                !user_id.is_empty() && uid == user_id
            })
            .cloned()
            .collect();
        let count = list.len();
        for t in list {
            t.request_pause();
        }
        count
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

    #[test]
    fn per_user_pause_and_recent_activity_isolation() {
        let tmp = std::env::temp_dir().join(format!("dv_prog_test_{}", uuid::Uuid::new_v4()));
        let tm = TaskManager::with_persistence_dir(&tmp);

        let a = tm.spawn_task_for_user("user-a", "migrate", "Migrate A", 10);
        let b = tm.spawn_task_for_user("user-b", "upload", "Upload B", 5);

        assert_eq!(tm.active_snapshots_for_user("user-a").len(), 1);
        assert_eq!(tm.active_snapshots_for_user("user-b").len(), 1);

        // Pausing user-a must NOT pause user-b
        assert_eq!(tm.pause_user("user-a"), 1);
        assert!(a.is_paused());
        assert!(!b.is_paused());

        a.finish_with_outcome("completed", "done");
        b.finish_with_outcome("completed", "done");

        let rec_a = tm.recent_snapshots_for_user("user-a");
        let rec_b = tm.recent_snapshots_for_user("user-b");
        assert_eq!(rec_a.len(), 1);
        assert_eq!(rec_a[0].status, "paused");
        assert_eq!(rec_b.len(), 1);
        assert_eq!(rec_b[0].status, "completed");

        tm.clear_recent_for_user("user-a");
        assert!(tm.recent_snapshots_for_user("user-a").is_empty());
        assert_eq!(tm.recent_snapshots_for_user("user-b").len(), 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
