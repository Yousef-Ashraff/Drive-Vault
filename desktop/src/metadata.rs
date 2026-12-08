use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub action: String,
    pub actor: String,
    pub timestamp: String,
    pub details: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditRecord {
    pub created_by: Option<String>,
    pub created_at: Option<String>,
    pub uploaded_by: Option<String>,
    pub uploaded_at: Option<String>,
    pub modified_by: Option<String>,
    pub modified_at: Option<String>,
    pub last_downloaded_by: Option<String>,
    pub last_downloaded_at: Option<String>,
    pub download_count: u64,
    pub activity: Vec<ActivityEvent>,
}

pub struct MetadataStore {
    file_path: PathBuf,
    lock: Mutex<()>,
}

fn now_formatted() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn normalize_key(relative_path: &str) -> String {
    relative_path
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_lowercase()
}

impl MetadataStore {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        Self {
            file_path: app_data_dir.join("metadata.json"),
            lock: Mutex::new(()),
        }
    }

    fn load_all(&self) -> HashMap<String, AuditRecord> {
        if !self.file_path.exists() {
            return HashMap::new();
        }
        fs::read_to_string(&self.file_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_all(&self, map: &HashMap<String, AuditRecord>) {
        if let Some(parent) = self.file_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(map) {
            let _ = fs::write(&self.file_path, json);
        }
    }

    fn push_event(rec: &mut AuditRecord, action: &str, actor: &str, timestamp: &str, details: &str) {
        rec.activity.insert(
            0,
            ActivityEvent {
                action: action.to_string(),
                actor: actor.to_string(),
                timestamp: timestamp.to_string(),
                details: details.to_string(),
            },
        );
        rec.activity.truncate(25);
    }

    pub fn get(&self, relative_path: &str) -> Option<AuditRecord> {
        let key = normalize_key(relative_path);
        if key.is_empty() {
            return None;
        }
        let _guard = self.lock.lock().unwrap();
        self.load_all().get(&key).cloned()
    }

    pub fn record_folder_created(&self, folder_rel: &str, actor: &str) {
        let key = normalize_key(folder_rel);
        if key.is_empty() {
            return;
        }
        let ts = now_formatted();
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();
        let rec = all.entry(key).or_default();
        rec.created_by = Some(actor.to_string());
        rec.created_at = Some(ts.clone());
        rec.modified_by = Some(actor.to_string());
        rec.modified_at = Some(ts.clone());
        Self::push_event(rec, "Created folder", actor, &ts, "Folder created");
        self.save_all(&all);
    }

    pub fn record_folder_uploaded(
        &self,
        folder_rel: &str,
        file_rels: &[String],
        actor: &str,
        mode: &str,
    ) {
        let folder_key = normalize_key(folder_rel);
        if folder_key.is_empty() {
            return;
        }
        let ts = now_formatted();
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();

        if mode == "replace" {
            // Clear stale child file metadata before writing new files
            let prefix = format!("{folder_key}/");
            all.retain(|k, _| !k.starts_with(&prefix));
        }

        let folder_rec = all.entry(folder_key.clone()).or_default();
        match mode {
            "create" => {
                folder_rec.created_by = Some(actor.to_string());
                folder_rec.created_at = Some(ts.clone());
                folder_rec.uploaded_by = Some(actor.to_string());
                folder_rec.uploaded_at = Some(ts.clone());
                folder_rec.modified_by = Some(actor.to_string());
                folder_rec.modified_at = Some(ts.clone());
                Self::push_event(
                    folder_rec,
                    "Uploaded folder",
                    actor,
                    &ts,
                    &format!("Uploaded {} file(s)", file_rels.len()),
                );
            }
            "replace" => {
                if folder_rec.created_by.is_none() {
                    folder_rec.created_by = Some(actor.to_string());
                    folder_rec.created_at = Some(ts.clone());
                }
                folder_rec.uploaded_by = Some(actor.to_string());
                folder_rec.uploaded_at = Some(ts.clone());
                folder_rec.modified_by = Some(actor.to_string());
                folder_rec.modified_at = Some(ts.clone());
                Self::push_event(
                    folder_rec,
                    "Replaced folder",
                    actor,
                    &ts,
                    &format!("Replaced with {} file(s)", file_rels.len()),
                );
            }
            "add_new" => {
                if folder_rec.uploaded_by.is_none() {
                    folder_rec.uploaded_by = Some(actor.to_string());
                    folder_rec.uploaded_at = Some(ts.clone());
                }
                if !file_rels.is_empty() {
                    folder_rec.modified_by = Some(actor.to_string());
                    folder_rec.modified_at = Some(ts.clone());
                    Self::push_event(
                        folder_rec,
                        "Added new files",
                        actor,
                        &ts,
                        &format!("Added {} new file(s)", file_rels.len()),
                    );
                }
            }
            _ => {}
        }

        for file_rel in file_rels {
            let fk = normalize_key(file_rel);
            if fk.is_empty() {
                continue;
            }
            let frec = all.entry(fk).or_default();
            frec.created_by.get_or_insert_with(|| actor.to_string());
            frec.created_at.get_or_insert_with(|| ts.clone());
            frec.uploaded_by = Some(actor.to_string());
            frec.uploaded_at = Some(ts.clone());
            frec.modified_by = Some(actor.to_string());
            frec.modified_at = Some(ts.clone());
            let action = if mode == "replace" {
                "Uploaded (folder replaced)"
            } else {
                "Uploaded file"
            };
            Self::push_event(frec, action, actor, &ts, &format!("In folder '{}'", folder_rel));
        }

        self.save_all(&all);
    }

    pub fn record_files_uploaded(&self, folder_rel: &str, uploaded_names: &[String], actor: &str) {
        if uploaded_names.is_empty() {
            return;
        }
        let folder_key = normalize_key(folder_rel);
        let ts = now_formatted();
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();

        if !folder_key.is_empty() {
            let folder_rec = all.entry(folder_key.clone()).or_default();
            folder_rec.modified_by = Some(actor.to_string());
            folder_rec.modified_at = Some(ts.clone());
            Self::push_event(
                folder_rec,
                "Uploaded files",
                actor,
                &ts,
                &format!("Added {} file(s): {}", uploaded_names.len(), uploaded_names.join(", ")),
            );
        }

        for name in uploaded_names {
            let rel = if folder_rel.trim().is_empty() {
                name.clone()
            } else {
                format!("{}/{}", folder_rel.trim_matches(['/', '\\']), name)
            };
            let fk = normalize_key(&rel);
            let frec = all.entry(fk).or_default();
            frec.created_by = Some(actor.to_string());
            frec.created_at = Some(ts.clone());
            frec.uploaded_by = Some(actor.to_string());
            frec.uploaded_at = Some(ts.clone());
            frec.modified_by = Some(actor.to_string());
            frec.modified_at = Some(ts.clone());
            Self::push_event(
                frec,
                "Uploaded file",
                actor,
                &ts,
                &format!("Uploaded into '{}'", folder_rel),
            );
        }

        self.save_all(&all);
    }

    pub fn record_downloaded(&self, relative_path: &str, actor: &str, format: &str) {
        let key = normalize_key(relative_path);
        if key.is_empty() {
            return;
        }
        let ts = now_formatted();
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();
        let rec = all.entry(key).or_default();
        rec.last_downloaded_by = Some(actor.to_string());
        rec.last_downloaded_at = Some(ts.clone());
        rec.download_count += 1;
        let label = match format {
            "zip" => "Downloaded as ZIP",
            "folder" => "Saved folder copy",
            _ => "Downloaded file",
        };
        Self::push_event(rec, label, actor, &ts, &format!("Total downloads: {}", rec.download_count));
        self.save_all(&all);
    }

    pub fn record_deleted(&self, relative_path: &str, item_type: &str, name: &str, actor: &str) {
        let key = normalize_key(relative_path);
        if key.is_empty() {
            return;
        }
        let ts = now_formatted();
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();

        if item_type == "folder" {
            let prefix = format!("{key}/");
            all.retain(|k, _| k != &key && !k.starts_with(&prefix));
        } else {
            all.remove(&key);
            // Record deletion in parent folder's modified audit & activity log
            if let Some(parent) = Path::new(&key).parent().and_then(|p| p.to_str()) {
                let pkey = normalize_key(parent);
                if !pkey.is_empty() {
                    let prec = all.entry(pkey).or_default();
                    prec.modified_by = Some(actor.to_string());
                    prec.modified_at = Some(ts.clone());
                    Self::push_event(
                        prec,
                        "Deleted file",
                        actor,
                        &ts,
                        &format!("Removed '{}'", name),
                    );
                }
            }
        }

        self.save_all(&all);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngCore;

    fn tmp_dir() -> PathBuf {
        let mut b = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut b);
        let p = std::env::temp_dir().join(format!("fr_meta_{}", hex::encode(b)));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn tracks_create_upload_download_modify_and_delete() {
        let dir = tmp_dir();
        let store = MetadataStore::new(&dir);

        store.record_folder_created("FolderX", "yousef");
        let f = store.get("FolderX").unwrap();
        assert_eq!(f.created_by.as_deref(), Some("yousef"));
        assert_eq!(f.modified_by.as_deref(), Some("yousef"));
        assert_eq!(f.activity.len(), 1);

        store.record_files_uploaded("FolderX", &["plan.dwg".into()], "ahmed");
        let file_meta = store.get("FolderX/plan.dwg").unwrap();
        assert_eq!(file_meta.uploaded_by.as_deref(), Some("ahmed"));
        assert_eq!(file_meta.created_by.as_deref(), Some("ahmed"));

        let f2 = store.get("FolderX").unwrap();
        assert_eq!(f2.modified_by.as_deref(), Some("ahmed"));
        assert_eq!(f2.activity.len(), 2);

        store.record_downloaded("FolderX/plan.dwg", "yousef", "file");
        let file_meta2 = store.get("FolderX/plan.dwg").unwrap();
        assert_eq!(file_meta2.last_downloaded_by.as_deref(), Some("yousef"));
        assert_eq!(file_meta2.download_count, 1);

        store.record_deleted("FolderX/plan.dwg", "file", "plan.dwg", "yousef");
        assert!(store.get("FolderX/plan.dwg").is_none());
        let f3 = store.get("FolderX").unwrap();
        assert_eq!(f3.modified_by.as_deref(), Some("yousef"));
        assert_eq!(f3.activity[0].action, "Deleted file");

        let _ = fs::remove_dir_all(&dir);
    }
}
