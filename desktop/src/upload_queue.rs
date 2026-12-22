use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingFileEntry {
    pub local_path: String,
    pub rel_in_folder: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingUploadJob {
    pub id: String,
    /// "folder_root" | "folder_nested" | "files"
    pub kind: String,
    /// Root folder name (e.g. "WhatsApp Video") or target folder path (e.g. "WhatsApp Video/Sent")
    pub target_folder: String,
    /// Original source folder path (if folder upload)
    pub source_folder: String,
    pub files: Vec<PendingFileEntry>,
    pub completed_rels: Vec<String>,
    pub created_at: String,
    #[serde(default)]
    pub stage_only: bool,
}

impl PendingUploadJob {
    pub fn remaining_files(&self) -> Vec<PendingFileEntry> {
        let done: std::collections::HashSet<String> = self
            .completed_rels
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        self.files
            .iter()
            .filter(|f| !done.contains(&f.rel_in_folder.to_lowercase()))
            .cloned()
            .collect()
    }
}

pub struct UploadQueueManager {
    path: PathBuf,
    lock: Mutex<()>,
}

impl UploadQueueManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        Self {
            path: app_data_dir.join("upload_queue.json"),
            lock: Mutex::new(()),
        }
    }

    pub fn load(&self) -> Option<PendingUploadJob> {
        let _g = self.lock.lock().unwrap();
        let text = fs::read_to_string(&self.path).ok()?;
        let job: PendingUploadJob = serde_json::from_str(&text).ok()?;
        if !job.stage_only && job.remaining_files().is_empty() {
            let _ = fs::remove_file(&self.path);
            return None;
        }
        Some(job)
    }

    pub fn save_new(
        &self,
        kind: &str,
        target_folder: &str,
        source_folder: &str,
        files: Vec<PendingFileEntry>,
    ) -> PendingUploadJob {
        let job = PendingUploadJob {
            id: uuid::Uuid::new_v4().to_string(),
            kind: kind.to_string(),
            target_folder: target_folder.to_string(),
            source_folder: source_folder.to_string(),
            files,
            completed_rels: Vec::new(),
            created_at: Utc::now().to_rfc3339(),
            stage_only: false,
        };
        let _g = self.lock.lock().unwrap();
        if let Ok(json) = serde_json::to_string(&job) {
            let tmp = self.path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.path);
            }
        }
        job
    }

    pub fn mark_completed(&self, job_id: &str, rel_in_folder: &str) {
        let _g = self.lock.lock().unwrap();
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        let Ok(mut job) = serde_json::from_str::<PendingUploadJob>(&text) else {
            return;
        };
        if job.id != job_id {
            return;
        }
        if !job
            .completed_rels
            .iter()
            .any(|s| s.eq_ignore_ascii_case(rel_in_folder))
        {
            job.completed_rels.push(rel_in_folder.to_string());
        }
        if let Ok(json) = serde_json::to_string(&job) {
            let tmp = self.path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.path);
            }
        }
    }

    pub fn clear(&self) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(&self.path);
    }
}
