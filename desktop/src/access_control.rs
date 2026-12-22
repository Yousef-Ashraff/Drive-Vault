use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessRule {
    /// If non-empty, only users whose lowercase username or email is in this list (or admins) may access.
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Optional salted SHA-256 hash formatted as "salt:hex".
    #[serde(default)]
    pub password_hash: Option<String>,
    #[serde(default)]
    pub set_by: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccessCheckResult {
    pub allowed: bool,
    pub requires_password: bool,
    pub is_restricted: bool,
    pub has_password: bool,
    /// The path where the rule is defined (self or an ancestor folder).
    pub locked_by_path: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicAccessInfo {
    pub path: String,
    pub allowed_users: Vec<String>,
    pub has_password: bool,
    pub is_restricted: bool,
    pub locked_by_path: Option<String>,
    pub unlocked: bool,
}

fn norm_key(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_lowercase()
}

fn ancestor_keys(path: &str) -> Vec<String> {
    let clean = norm_key(path);
    if clean.is_empty() {
        return Vec::new();
    }
    let parts: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    let mut keys = Vec::with_capacity(parts.len());
    for i in (1..=parts.len()).rev() {
        keys.push(parts[..i].join("/"));
    }
    keys
}

pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let salt_hex = hex::encode(salt);
    let mut hasher = Sha256::new();
    hasher.update(salt_hex.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("{salt_hex}:{digest}")
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    let Some((salt_hex, expected_hex)) = stored.split_once(':') else {
        return false;
    };
    let mut hasher = Sha256::new();
    hasher.update(salt_hex.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    let actual_hex = hex::encode(hasher.finalize());
    actual_hex == expected_hex
}

pub struct AccessControlManager {
    file_path: PathBuf,
    rules: Mutex<HashMap<String, AccessRule>>,
    /// Session-unlocked paths per user_id: (user_id, normalized_rule_path)
    unlocked: Mutex<HashSet<(String, String)>>,
}

impl AccessControlManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        let file_path = app_data_dir.join("access_control.json");
        let rules: HashMap<String, AccessRule> = fs::read_to_string(&file_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            file_path,
            rules: Mutex::new(rules),
            unlocked: Mutex::new(HashSet::new()),
        }
    }

    pub fn load_from_json_str(&self, json_str: &str) {
        if let Ok(remote) = serde_json::from_str::<HashMap<String, AccessRule>>(json_str) {
            let mut guard = self.rules.lock().unwrap();
            *guard = remote;
            self.save_locked(&guard);
        }
    }

    pub fn export_json_bytes(&self) -> Vec<u8> {
        let guard = self.rules.lock().unwrap();
        serde_json::to_vec_pretty(&*guard).unwrap_or_else(|_| b"{}".to_vec())
    }

    fn save_locked(&self, map: &HashMap<String, AccessRule>) {
        if let Ok(json) = serde_json::to_string_pretty(map) {
            let tmp = self.file_path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.file_path);
            }
        }
    }

    pub fn set_rule(
        &self,
        path: &str,
        allowed_users: Vec<String>,
        new_password: Option<String>,
        clear_password: bool,
        actor: &str,
    ) -> AccessRule {
        let key = norm_key(path);
        let mut clean_users: Vec<String> = allowed_users
            .into_iter()
            .map(|u| u.trim().to_lowercase())
            .filter(|u| !u.is_empty())
            .collect();
        clean_users.sort();
        clean_users.dedup();

        let mut guard = self.rules.lock().unwrap();
        let existing_hash = guard.get(&key).and_then(|r| r.password_hash.clone());
        let password_hash = if clear_password {
            None
        } else if let Some(pw) = new_password.filter(|s| !s.is_empty()) {
            Some(hash_password(&pw))
        } else {
            existing_hash.clone()
        };

        let rule = AccessRule {
            allowed_users: clean_users,
            password_hash,
            set_by: actor.to_string(),
            updated_at: Utc::now().to_rfc3339(),
        };

        if rule.allowed_users.is_empty() && rule.password_hash.is_none() {
            guard.remove(&key);
        } else {
            guard.insert(key.clone(), rule.clone());
        }
        self.save_locked(&guard);

        // If password changed or cleared, invalidate previous unlocks for this path
        if clear_password || rule.password_hash != existing_hash {
            self.unlocked.lock().unwrap().retain(|(_, p)| p != &key);
        }
        rule
    }

    pub fn get_info(&self, path: &str, user_id: &str, is_admin: bool) -> PublicAccessInfo {
        let key = norm_key(path);
        let guard = self.rules.lock().unwrap();
        let unlocked_set = self.unlocked.lock().unwrap();

        let direct = guard.get(&key);
        let mut allowed_users = direct
            .map(|r| r.allowed_users.clone())
            .unwrap_or_default();
        let mut has_password = direct.and_then(|r| r.password_hash.as_ref()).is_some();
        let mut is_restricted = !allowed_users.is_empty();
        let mut locked_by_path: Option<String> = None;

        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                if !r.allowed_users.is_empty() && allowed_users.is_empty() {
                    allowed_users = r.allowed_users.clone();
                    is_restricted = true;
                }
                if r.password_hash.is_some() {
                    has_password = true;
                    if locked_by_path.is_none() {
                        locked_by_path = Some(anc);
                    }
                }
            }
        }

        let unlocked = is_admin
            || !has_password
            || locked_by_path
                .as_deref()
                .map(|lp| unlocked_set.contains(&(user_id.to_string(), lp.to_string())))
                .unwrap_or(true);

        PublicAccessInfo {
            path: key,
            allowed_users,
            has_password,
            is_restricted,
            locked_by_path,
            unlocked,
        }
    }

    pub fn check_access(
        &self,
        path: &str,
        user_id: &str,
        username: &str,
        email: &str,
        is_admin: bool,
    ) -> AccessCheckResult {
        let guard = self.rules.lock().unwrap();
        let unlocked_set = self.unlocked.lock().unwrap();
        let uname = username.trim().to_lowercase();
        let mail = email.trim().to_lowercase();

        let mut is_restricted = false;
        let mut has_password = false;
        let mut locked_by_path: Option<String> = None;

        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                if !r.allowed_users.is_empty() {
                    is_restricted = true;
                    let user_ok = is_admin
                        || r.allowed_users.contains(&uname)
                        || r.allowed_users.contains(&mail);
                    if !user_ok {
                        return AccessCheckResult {
                            allowed: false,
                            requires_password: false,
                            is_restricted: true,
                            has_password: r.password_hash.is_some(),
                            locked_by_path: Some(anc),
                            reason: "Access denied. Only assigned users or an Admin can open or download this item.".into(),
                        };
                    }
                }
                if r.password_hash.is_some() {
                    has_password = true;
                    if locked_by_path.is_none() {
                        locked_by_path = Some(anc.clone());
                    }
                    if !is_admin && !unlocked_set.contains(&(user_id.to_string(), anc.clone())) {
                        return AccessCheckResult {
                            allowed: false,
                            requires_password: true,
                            is_restricted,
                            has_password: true,
                            locked_by_path: Some(anc),
                            reason: "This item is password-protected. Please enter the password to continue.".into(),
                        };
                    }
                }
            }
        }

        AccessCheckResult {
            allowed: true,
            requires_password: false,
            is_restricted,
            has_password,
            locked_by_path,
            reason: String::new(),
        }
    }

    pub fn unlock_with_password(&self, path: &str, user_id: &str, password: &str) -> Result<bool, String> {
        let guard = self.rules.lock().unwrap();
        let mut matched_any = false;
        let mut to_unlock = Vec::new();
        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                if let Some(ref hash) = r.password_hash {
                    matched_any = true;
                    if !verify_password(password, hash) {
                        return Err("Incorrect password. Please try again.".into());
                    }
                    to_unlock.push(anc);
                }
            }
        }
        drop(guard);
        if matched_any {
            let mut u = self.unlocked.lock().unwrap();
            for p in to_unlock {
                u.insert((user_id.to_string(), p));
            }
        }
        Ok(true)
    }

    pub fn all_summary(&self) -> HashMap<String, (bool, bool)> {
        let guard = self.rules.lock().unwrap();
        guard
            .iter()
            .map(|(k, r)| (k.clone(), (!r.allowed_users.is_empty(), r.password_hash.is_some())))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_and_password_inheritance_work() {
        let dir = std::env::temp_dir().join(format!("dv_acl_test_{}", uuid::Uuid::new_v4()));
        let mgr = AccessControlManager::new(&dir);
        mgr.set_rule(
            "SecretFolder",
            vec!["alice".into()],
            Some("pass123".into()),
            false,
            "admin",
        );

        // Bob is blocked completely (not in allowed_users)
        let bob = mgr.check_access("SecretFolder/sub/file.pdf", "u-bob", "bob", "bob@x.com", false);
        assert!(!bob.allowed);
        assert!(!bob.requires_password);

        // Alice needs password
        let alice = mgr.check_access("SecretFolder/sub/file.pdf", "u-alice", "alice", "a@x.com", false);
        assert!(!alice.allowed);
        assert!(alice.requires_password);

        // Wrong password rejected
        assert!(mgr.unlock_with_password("SecretFolder/sub/file.pdf", "u-alice", "wrong").is_err());
        // Right password unlocks parent rule for Alice
        assert!(mgr.unlock_with_password("SecretFolder/sub/file.pdf", "u-alice", "pass123").is_ok());
        let alice2 = mgr.check_access("SecretFolder/sub/file.pdf", "u-alice", "alice", "a@x.com", false);
        assert!(alice2.allowed);

        // Admin always allowed
        let admin = mgr.check_access("SecretFolder/sub/file.pdf", "u-admin", "admin", "ad@x.com", true);
        assert!(admin.allowed);

        let _ = fs::remove_dir_all(&dir);
    }
}
