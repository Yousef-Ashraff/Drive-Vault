use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum UndoAction {
    CreatedFolder {
        name: String,
    },
    UploadedFolder {
        name: String,
    },
    UploadedFiles {
        folder: String,
        names: Vec<String>,
    },
    DeletedFile {
        folder: String,
        name: String,
        backup_path: PathBuf,
    },
    DeletedFolder {
        name: String,
        backup_dir: PathBuf,
    },
}

pub struct UndoManager {
    trash_root: PathBuf,
    undo_stacks: Mutex<HashMap<String, Vec<UndoAction>>>,
    redo_stacks: Mutex<HashMap<String, Vec<UndoAction>>>,
}

impl UndoManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let trash_root = app_data_dir.join("undo_trash");
        // Clean stale trash from previous sessions on startup
        let _ = fs::remove_dir_all(&trash_root);
        let _ = fs::create_dir_all(&trash_root);
        Self {
            trash_root,
            undo_stacks: Mutex::new(HashMap::new()),
            redo_stacks: Mutex::new(HashMap::new()),
        }
    }

    pub fn alloc_backup_dir(&self, label: &str) -> Result<PathBuf, String> {
        let id = Uuid::new_v4().to_string();
        let dir = self.trash_root.join(format!("{label}_{id}"));
        fs::create_dir_all(&dir).map_err(|e| format!("Failed to create undo backup dir: {e}"))?;
        Ok(dir)
    }

    pub fn push_undo(&self, user_id: &str, action: UndoAction) {
        let mut stacks = self.undo_stacks.lock().unwrap();
        let stack = stacks.entry(user_id.to_string()).or_default();
        stack.push(action);
        if stack.len() > 15 {
            let removed = stack.remove(0);
            Self::cleanup_action(&removed);
        }
        // Any new action clears the redo stack
        let mut redos = self.redo_stacks.lock().unwrap();
        if let Some(old_redos) = redos.remove(user_id) {
            for a in old_redos {
                Self::cleanup_action(&a);
            }
        }
    }

    pub fn pop_undo(&self, user_id: &str) -> Option<UndoAction> {
        self.undo_stacks
            .lock()
            .unwrap()
            .get_mut(user_id)
            .and_then(|s| s.pop())
    }

    pub fn push_redo(&self, user_id: &str, action: UndoAction) {
        let mut stacks = self.redo_stacks.lock().unwrap();
        let stack = stacks.entry(user_id.to_string()).or_default();
        stack.push(action);
        if stack.len() > 15 {
            let removed = stack.remove(0);
            Self::cleanup_action(&removed);
        }
    }

    pub fn pop_redo(&self, user_id: &str) -> Option<UndoAction> {
        self.redo_stacks
            .lock()
            .unwrap()
            .get_mut(user_id)
            .and_then(|s| s.pop())
    }

    pub fn push_undo_without_clearing_redo(&self, user_id: &str, action: UndoAction) {
        let mut stacks = self.undo_stacks.lock().unwrap();
        let stack = stacks.entry(user_id.to_string()).or_default();
        stack.push(action);
        if stack.len() > 15 {
            let removed = stack.remove(0);
            Self::cleanup_action(&removed);
        }
    }

    fn cleanup_action(action: &UndoAction) {
        match action {
            UndoAction::DeletedFile { backup_path, .. } => {
                if let Some(parent) = backup_path.parent() {
                    let _ = fs::remove_dir_all(parent);
                }
            }
            UndoAction::DeletedFolder { backup_dir, .. } => {
                let _ = fs::remove_dir_all(backup_dir);
            }
            _ => {}
        }
    }
}
