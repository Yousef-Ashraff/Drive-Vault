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
    /// "folder_root" | "folder_replace" | "folder_merge" | "folder_add_new" | "folder_nested" | "files"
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDeleteItem {
    pub account_id: String,
    pub file_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDeleteJob {
    pub id: String,
    pub target_path: String,
    pub total_files: usize,
    /// Exact DB file IDs that existed when delete started (keeps friend's newly added files safe on resume)
    #[serde(default)]
    pub snapshot_file_ids: Vec<String>,
    /// Google Drive items already moved to Trash (`trashed: true`)
    pub trashed_items: Vec<PendingDeleteItem>,
    pub phase: String, // "trashing" | "committing"
    pub created_at: String,
}

pub struct UploadQueueManager {
    path: PathBuf,
    delete_path: PathBuf,
    lock: Mutex<()>,
}

impl UploadQueueManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        Self {
            path: app_data_dir.join("upload_queue.json"),
            delete_path: app_data_dir.join("delete_queue.json"),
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

    pub fn protected_source_path(&self) -> Option<String> {
        self.load()
            .map(|j| j.source_folder)
            .filter(|s| !s.trim().is_empty())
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

    // ---------- Delete recovery queue ----------
    pub fn load_delete(&self) -> Option<PendingDeleteJob> {
        let _g = self.lock.lock().unwrap();
        let text = fs::read_to_string(&self.delete_path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save_delete(
        &self,
        target_path: &str,
        total_files: usize,
        snapshot_file_ids: Vec<String>,
    ) -> PendingDeleteJob {
        let job = PendingDeleteJob {
            id: uuid::Uuid::new_v4().to_string(),
            target_path: target_path.to_string(),
            total_files,
            snapshot_file_ids,
            trashed_items: Vec::new(),
            phase: "trashing".to_string(),
            created_at: Utc::now().to_rfc3339(),
        };
        let _g = self.lock.lock().unwrap();
        if let Ok(json) = serde_json::to_string(&job) {
            let tmp = self.delete_path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.delete_path);
            }
        }
        job
    }

    pub fn append_delete_trashed(&self, job_id: &str, items: Vec<PendingDeleteItem>) {
        let _g = self.lock.lock().unwrap();
        let Ok(text) = fs::read_to_string(&self.delete_path) else {
            return;
        };
        let Ok(mut job) = serde_json::from_str::<PendingDeleteJob>(&text) else {
            return;
        };
        if job.id != job_id {
            return;
        }
        job.trashed_items.extend(items);
        if let Ok(json) = serde_json::to_string(&job) {
            let tmp = self.delete_path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.delete_path);
            }
        }
    }

    pub fn set_delete_phase(&self, job_id: &str, phase: &str) {
        let _g = self.lock.lock().unwrap();
        let Ok(text) = fs::read_to_string(&self.delete_path) else {
            return;
        };
        let Ok(mut job) = serde_json::from_str::<PendingDeleteJob>(&text) else {
            return;
        };
        if job.id != job_id {
            return;
        }
        job.phase = phase.to_string();
        if let Ok(json) = serde_json::to_string(&job) {
            let tmp = self.delete_path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.delete_path);
            }
        }
    }

    pub fn clear_delete(&self) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(&self.delete_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_and_delete_queues_checkpoint_and_recover() {
        let dir = std::env::temp_dir().join(format!("dv_q_test_{}", uuid::Uuid::new_v4()));
        let q = UploadQueueManager::new(&dir);

        let up = q.save_new(
            "folder_root",
            "Photos",
            r"C:\Temp\drive_vault_mtp_abc\Photos",
            vec![
                PendingFileEntry {
                    local_path: "a.jpg".into(),
                    rel_in_folder: "a.jpg".into(),
                    size_bytes: 10,
                },
                PendingFileEntry {
                    local_path: "b.jpg".into(),
                    rel_in_folder: "sub/b.jpg".into(),
                    size_bytes: 20,
                },
            ],
        );
        q.mark_completed(&up.id, "a.jpg");
        let loaded = q.load().unwrap();
        assert_eq!(loaded.completed_rels.len(), 1);
        assert_eq!(loaded.remaining_files().len(), 1);
        assert_eq!(loaded.remaining_files()[0].rel_in_folder, "sub/b.jpg");
        assert!(q.protected_source_path().unwrap().contains("drive_vault_mtp_abc"));
        q.clear();
        assert!(q.load().is_none());

        let del = q.save_delete("OldFolder", 12, vec!["db-id-1".into(), "db-id-2".into()]);
        q.append_delete_trashed(
            &del.id,
            vec![PendingDeleteItem {
                account_id: "1".into(),
                file_id: "f123".into(),
            }],
        );
        q.set_delete_phase(&del.id, "committing");
        let dl = q.load_delete().unwrap();
        assert_eq!(dl.target_path, "OldFolder");
        assert_eq!(dl.snapshot_file_ids, vec!["db-id-1", "db-id-2"]);
        assert_eq!(dl.trashed_items.len(), 1);
        assert_eq!(dl.phase, "committing");
        q.clear_delete();
        assert!(q.load_delete().is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
