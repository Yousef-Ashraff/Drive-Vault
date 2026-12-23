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
    #[serde(default)]
    pub user_id: String,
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
    #[serde(default)]
    pub user_id: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingMigrationFile {
    pub db_file_id: String,
    pub file_name: String,
    pub storage_key: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub folder_id: String,
    pub folder_name: String,
    pub rel_in_folder: String,
    /// "gdrive:<id>" or "supabase"
    pub target_storage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingMigrationJob {
    pub id: String,
    #[serde(default)]
    pub user_id: String,
    pub source_account_id: String,
    pub source_label: String,
    pub files: Vec<PendingMigrationFile>,
    pub completed_file_ids: Vec<String>,
    pub created_at: String,
}

impl PendingMigrationJob {
    pub fn remaining_count(&self) -> usize {
        let done: std::collections::HashSet<&str> = self
            .completed_file_ids
            .iter()
            .map(|s| s.as_str())
            .collect();
        self.files
            .iter()
            .filter(|f| !done.contains(f.db_file_id.as_str()))
            .count()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDownloadFile {
    pub rel_in_folder: String,
    pub storage_key: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDownloadJob {
    pub id: String,
    #[serde(default)]
    pub user_id: String,
    /// "file" | "folder" | "zip"
    pub kind: String,
    pub source_path: String,
    pub destination_path: String,
    pub files: Vec<PendingDownloadFile>,
    pub completed_rels: Vec<String>,
    pub created_at: String,
}

impl PendingDownloadJob {
    pub fn remaining_count(&self) -> usize {
        let done: std::collections::HashSet<String> = self
            .completed_rels
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        self.files
            .iter()
            .filter(|f| !done.contains(&f.rel_in_folder.to_lowercase()))
            .count()
    }
}

fn sanitize_uid(user_id: &str) -> String {
    let cleaned: String = user_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

#[derive(Clone)]
pub struct UploadQueueManager {
    dir: PathBuf,
    legacy_upload_path: PathBuf,
    legacy_delete_path: PathBuf,
    lock: std::sync::Arc<Mutex<()>>,
}

impl UploadQueueManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        Self {
            dir: app_data_dir.to_path_buf(),
            legacy_upload_path: app_data_dir.join("upload_queue.json"),
            legacy_delete_path: app_data_dir.join("delete_queue.json"),
            lock: std::sync::Arc::new(Mutex::new(())),
        }
    }

    fn upload_path_for(&self, user_id: &str) -> PathBuf {
        self.dir
            .join(format!("upload_queue_{}.json", sanitize_uid(user_id)))
    }

    fn delete_path_for(&self, user_id: &str) -> PathBuf {
        self.dir
            .join(format!("delete_queue_{}.json", sanitize_uid(user_id)))
    }

    fn migration_path_for(&self, user_id: &str) -> PathBuf {
        self.dir
            .join(format!("migration_queue_{}.json", sanitize_uid(user_id)))
    }

    fn download_path_for(&self, user_id: &str) -> PathBuf {
        self.dir
            .join(format!("download_queue_{}.json", sanitize_uid(user_id)))
    }

    fn write_atomic<T: Serialize>(path: &Path, val: &T) {
        if let Ok(json) = serde_json::to_string(val) {
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    /// Return ALL source paths referenced by ANY user's unfinished upload queue
    /// (so Account B launching the app never deletes Account A's staged MTP temp folder).
    pub fn all_protected_source_paths(&self) -> Vec<String> {
        let _g = self.lock.lock().unwrap();
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "upload_queue.json"
                || (name.starts_with("upload_queue_") && name.ends_with(".json"))
            {
                if let Ok(text) = fs::read_to_string(entry.path()) {
                    if let Ok(job) = serde_json::from_str::<PendingUploadJob>(&text) {
                        if !job.source_folder.trim().is_empty() {
                            out.push(job.source_folder);
                        }
                    }
                }
            }
        }
        out
    }

    // ---------- Upload Queue (per-user) ----------
    pub fn load_for_user(&self, user_id: &str) -> Option<PendingUploadJob> {
        let _g = self.lock.lock().unwrap();
        let p = self.upload_path_for(user_id);
        let text = fs::read_to_string(&p)
            .ok()
            .or_else(|| {
                // Only migrate legacy unscoped queue if empty user_id matches
                let t = fs::read_to_string(&self.legacy_upload_path).ok()?;
                let j: PendingUploadJob = serde_json::from_str(&t).ok()?;
                if j.user_id.is_empty() || j.user_id == user_id {
                    Some(t)
                } else {
                    None
                }
            })?;
        let mut job: PendingUploadJob = serde_json::from_str(&text).ok()?;
        if !job.user_id.is_empty() && job.user_id != user_id {
            return None;
        }
        if job.user_id.is_empty() {
            job.user_id = user_id.to_string();
        }
        if !job.stage_only && job.remaining_files().is_empty() {
            let _ = fs::remove_file(&p);
            let _ = fs::remove_file(&self.legacy_upload_path);
            return None;
        }
        Some(job)
    }

    pub fn save_new_for_user(
        &self,
        user_id: &str,
        kind: &str,
        target_folder: &str,
        source_folder: &str,
        files: Vec<PendingFileEntry>,
    ) -> PendingUploadJob {
        let job = PendingUploadJob {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            kind: kind.to_string(),
            target_folder: target_folder.to_string(),
            source_folder: source_folder.to_string(),
            files,
            completed_rels: Vec::new(),
            created_at: Utc::now().to_rfc3339(),
            stage_only: false,
        };
        let _g = self.lock.lock().unwrap();
        Self::write_atomic(&self.upload_path_for(user_id), &job);
        job
    }

    pub fn mark_completed_for_user(&self, user_id: &str, job_id: &str, rel_in_folder: &str) {
        let _g = self.lock.lock().unwrap();
        let p = self.upload_path_for(user_id);
        let Ok(text) = fs::read_to_string(&p) else {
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
        Self::write_atomic(&p, &job);
    }

    pub fn clear_for_user(&self, user_id: &str) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(self.upload_path_for(user_id));
        if let Ok(text) = fs::read_to_string(&self.legacy_upload_path) {
            if let Ok(job) = serde_json::from_str::<PendingUploadJob>(&text) {
                if job.user_id.is_empty() || job.user_id == user_id {
                    let _ = fs::remove_file(&self.legacy_upload_path);
                }
            }
        }
    }

    // Backwards-compatible shims used by older helper calls
    pub fn mark_completed(&self, job_id: &str, rel_in_folder: &str) {
        let _g = self.lock.lock().unwrap();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !(name == "upload_queue.json"
                || (name.starts_with("upload_queue_") && name.ends_with(".json")))
            {
                continue;
            }
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if let Ok(mut job) = serde_json::from_str::<PendingUploadJob>(&text) {
                    if job.id == job_id {
                        if !job
                            .completed_rels
                            .iter()
                            .any(|s| s.eq_ignore_ascii_case(rel_in_folder))
                        {
                            job.completed_rels.push(rel_in_folder.to_string());
                        }
                        Self::write_atomic(&entry.path(), &job);
                        return;
                    }
                }
            }
        }
    }

    // ---------- Delete Queue (per-user) ----------
    pub fn load_delete_for_user(&self, user_id: &str) -> Option<PendingDeleteJob> {
        let _g = self.lock.lock().unwrap();
        let p = self.delete_path_for(user_id);
        let text = fs::read_to_string(&p)
            .ok()
            .or_else(|| {
                let t = fs::read_to_string(&self.legacy_delete_path).ok()?;
                let j: PendingDeleteJob = serde_json::from_str(&t).ok()?;
                if j.user_id.is_empty() || j.user_id == user_id {
                    Some(t)
                } else {
                    None
                }
            })?;
        let job: PendingDeleteJob = serde_json::from_str(&text).ok()?;
        if !job.user_id.is_empty() && job.user_id != user_id {
            return None;
        }
        Some(job)
    }

    pub fn save_delete_for_user(
        &self,
        user_id: &str,
        target_path: &str,
        total_files: usize,
        snapshot_file_ids: Vec<String>,
    ) -> PendingDeleteJob {
        let job = PendingDeleteJob {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            target_path: target_path.to_string(),
            total_files,
            snapshot_file_ids,
            trashed_items: Vec::new(),
            phase: "trashing".to_string(),
            created_at: Utc::now().to_rfc3339(),
        };
        let _g = self.lock.lock().unwrap();
        Self::write_atomic(&self.delete_path_for(user_id), &job);
        job
    }

    pub fn append_delete_trashed(&self, job_id: &str, items: Vec<PendingDeleteItem>) {
        let _g = self.lock.lock().unwrap();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !(name == "delete_queue.json"
                || (name.starts_with("delete_queue_") && name.ends_with(".json")))
            {
                continue;
            }
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if let Ok(mut job) = serde_json::from_str::<PendingDeleteJob>(&text) {
                    if job.id == job_id {
                        job.trashed_items.extend(items);
                        Self::write_atomic(&entry.path(), &job);
                        return;
                    }
                }
            }
        }
    }

    pub fn set_delete_phase(&self, job_id: &str, phase: &str) {
        let _g = self.lock.lock().unwrap();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !(name == "delete_queue.json"
                || (name.starts_with("delete_queue_") && name.ends_with(".json")))
            {
                continue;
            }
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if let Ok(mut job) = serde_json::from_str::<PendingDeleteJob>(&text) {
                    if job.id == job_id {
                        job.phase = phase.to_string();
                        Self::write_atomic(&entry.path(), &job);
                        return;
                    }
                }
            }
        }
    }

    pub fn clear_delete_for_user(&self, user_id: &str) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(self.delete_path_for(user_id));
        if let Ok(text) = fs::read_to_string(&self.legacy_delete_path) {
            if let Ok(job) = serde_json::from_str::<PendingDeleteJob>(&text) {
                if job.user_id.is_empty() || job.user_id == user_id {
                    let _ = fs::remove_file(&self.legacy_delete_path);
                }
            }
        }
    }

    pub fn clear_delete(&self) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(&self.legacy_delete_path);
    }

    // ---------- Migration Queue (per-user) ----------
    pub fn load_migration_for_user(&self, user_id: &str) -> Option<PendingMigrationJob> {
        let _g = self.lock.lock().unwrap();
        let text = fs::read_to_string(self.migration_path_for(user_id)).ok()?;
        let job: PendingMigrationJob = serde_json::from_str(&text).ok()?;
        if job.remaining_count() == 0 {
            let _ = fs::remove_file(self.migration_path_for(user_id));
            return None;
        }
        Some(job)
    }

    pub fn save_migration_for_user(
        &self,
        user_id: &str,
        source_account_id: &str,
        source_label: &str,
        files: Vec<PendingMigrationFile>,
    ) -> PendingMigrationJob {
        let job = PendingMigrationJob {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            source_account_id: source_account_id.to_string(),
            source_label: source_label.to_string(),
            files,
            completed_file_ids: Vec::new(),
            created_at: Utc::now().to_rfc3339(),
        };
        let _g = self.lock.lock().unwrap();
        Self::write_atomic(&self.migration_path_for(user_id), &job);
        job
    }

    pub fn mark_migration_file_completed(&self, user_id: &str, job_id: &str, db_file_id: &str) {
        let _g = self.lock.lock().unwrap();
        let p = self.migration_path_for(user_id);
        let Ok(text) = fs::read_to_string(&p) else {
            return;
        };
        let Ok(mut job) = serde_json::from_str::<PendingMigrationJob>(&text) else {
            return;
        };
        if job.id != job_id {
            return;
        }
        if !job.completed_file_ids.iter().any(|s| s == db_file_id) {
            job.completed_file_ids.push(db_file_id.to_string());
        }
        Self::write_atomic(&p, &job);
    }

    pub fn clear_migration_for_user(&self, user_id: &str) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(self.migration_path_for(user_id));
    }

    // ---------- Download Queue (per-user) ----------
    pub fn load_download_for_user(&self, user_id: &str) -> Option<PendingDownloadJob> {
        let _g = self.lock.lock().unwrap();
        let text = fs::read_to_string(self.download_path_for(user_id)).ok()?;
        let job: PendingDownloadJob = serde_json::from_str(&text).ok()?;
        if job.remaining_count() == 0 {
            let _ = fs::remove_file(self.download_path_for(user_id));
            return None;
        }
        Some(job)
    }

    pub fn save_download_for_user(
        &self,
        user_id: &str,
        kind: &str,
        source_path: &str,
        destination_path: &str,
        files: Vec<PendingDownloadFile>,
    ) -> PendingDownloadJob {
        let job = PendingDownloadJob {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            kind: kind.to_string(),
            source_path: source_path.to_string(),
            destination_path: destination_path.to_string(),
            files,
            completed_rels: Vec::new(),
            created_at: Utc::now().to_rfc3339(),
        };
        let _g = self.lock.lock().unwrap();
        Self::write_atomic(&self.download_path_for(user_id), &job);
        job
    }

    pub fn mark_download_completed(&self, user_id: &str, job_id: &str, rel_in_folder: &str) {
        let _g = self.lock.lock().unwrap();
        let p = self.download_path_for(user_id);
        let Ok(text) = fs::read_to_string(&p) else {
            return;
        };
        let Ok(mut job) = serde_json::from_str::<PendingDownloadJob>(&text) else {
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
        Self::write_atomic(&p, &job);
    }

    pub fn clear_download_for_user(&self, user_id: &str) {
        let _g = self.lock.lock().unwrap();
        let _ = fs::remove_file(self.download_path_for(user_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_account_queues_isolate_users_and_protect_mtp() {
        let dir = std::env::temp_dir().join(format!("dv_q_test_{}", uuid::Uuid::new_v4()));
        let q = UploadQueueManager::new(&dir);

        let up_a = q.save_new_for_user(
            "user-a",
            "folder_root",
            "Photos",
            r"C:\Temp\drive_vault_mtp_aaa\Photos",
            vec![PendingFileEntry {
                local_path: "a.mp4".into(),
                rel_in_folder: "a.mp4".into(),
                size_bytes: 100,
            }],
        );
        // User B must NOT see User A's upload queue
        assert!(q.load_for_user("user-b").is_none());
        assert_eq!(q.load_for_user("user-a").unwrap().id, up_a.id);

        // Protected MTP paths must include User A's temp dir even when User B launches
        let prot = q.all_protected_source_paths();
        assert!(prot.iter().any(|p| p.contains("drive_vault_mtp_aaa")));

        // Per-user migration & download isolation
        q.save_migration_for_user(
            "user-a",
            "1",
            "Drive #1",
            vec![PendingMigrationFile {
                db_file_id: "f1".into(),
                file_name: "v.mp4".into(),
                storage_key: "gdrive:1:abc".into(),
                size_bytes: 500,
                sha256: "deadbeef".into(),
                folder_id: "fld".into(),
                folder_name: "Videos".into(),
                rel_in_folder: "v.mp4".into(),
                target_storage: "gdrive:2".into(),
            }],
        );
        assert!(q.load_migration_for_user("user-b").is_none());
        assert_eq!(q.load_migration_for_user("user-a").unwrap().remaining_count(), 1);

        q.save_download_for_user(
            "user-a",
            "folder",
            "Videos",
            r"D:\Videos",
            vec![PendingDownloadFile {
                rel_in_folder: "v.mp4".into(),
                storage_key: "gdrive:1:abc".into(),
                size_bytes: 500,
                sha256: "deadbeef".into(),
            }],
        );
        assert!(q.load_download_for_user("user-b").is_none());
        assert_eq!(q.load_download_for_user("user-a").unwrap().remaining_count(), 1);

        q.clear_for_user("user-a");
        q.clear_migration_for_user("user-a");
        q.clear_download_for_user("user-a");
        let _ = fs::remove_dir_all(&dir);
    }
}
