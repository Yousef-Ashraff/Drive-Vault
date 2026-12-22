use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Primary owner account(s) that always hold Super Admin override privileges.
pub fn is_super_admin(username: &str, email: &str) -> bool {
    let u = username.trim().to_lowercase();
    let e = email.trim().to_lowercase();
    if let Ok(env_sa) = std::env::var("SUPER_ADMIN_EMAIL") {
        let env_clean = env_sa.trim().to_lowercase();
        if !env_clean.is_empty() && e == env_clean {
            return true;
        }
    }
    e == "yousefashraf970@gmail.com" || u == "yousef"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessRule {
    /// If non-empty, only users whose lowercase username or email is in this list (plus lock owner & Super Admin) may access.
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Optional salted SHA-256 hash formatted as "salt:hex".
    #[serde(default)]
    pub password_hash: Option<String>,
    /// Reversibly obfuscated/encrypted copy of the password so allowed users, the lock owner,
    /// and the Super Admin can reveal it if forgotten. Format: "salt_hex:cipher_hex".
    #[serde(default)]
    pub password_enc: Option<String>,
    /// Username of the admin who created/owns this lock.
    #[serde(default)]
    pub set_by: String,
    #[serde(default)]
    pub set_by_email: String,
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
    pub locked_by_user: Option<String>,
    pub can_manage: bool,
    pub can_reveal_password: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicAccessInfo {
    pub path: String,
    pub allowed_users: Vec<String>,
    pub has_password: bool,
    pub is_restricted: bool,
    pub locked_by_path: Option<String>,
    pub locked_by_user: Option<String>,
    pub can_manage: bool,
    pub can_reveal_password: bool,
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

fn derive_stream_key(salt_hex: &str, length: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(length);
    let mut counter: u32 = 0;
    while out.len() < length {
        let mut h = Sha256::new();
        h.update(b"DriveVault-ACL-v1:");
        h.update(salt_hex.as_bytes());
        h.update(b":");
        h.update(counter.to_le_bytes());
        out.extend_from_slice(&h.finalize());
        counter += 1;
    }
    out.truncate(length);
    out
}

pub fn encrypt_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let salt_hex = hex::encode(salt);
    let raw = password.as_bytes();
    let key = derive_stream_key(&salt_hex, raw.len());
    let cipher: Vec<u8> = raw.iter().zip(key.iter()).map(|(b, k)| b ^ k).collect();
    format!("{salt_hex}:{}", hex::encode(cipher))
}

pub fn decrypt_password(enc: &str) -> Option<String> {
    let (salt_hex, cipher_hex) = enc.split_once(':')?;
    let cipher = hex::decode(cipher_hex).ok()?;
    let key = derive_stream_key(salt_hex, cipher.len());
    let plain: Vec<u8> = cipher.iter().zip(key.iter()).map(|(b, k)| b ^ k).collect();
    String::from_utf8(plain).ok()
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

fn is_rule_owner(rule: &AccessRule, username: &str, email: &str) -> bool {
    let u = username.trim().to_lowercase();
    let e = email.trim().to_lowercase();
    (!rule.set_by.is_empty() && rule.set_by.trim().to_lowercase() == u)
        || (!rule.set_by_email.is_empty() && rule.set_by_email.trim().to_lowercase() == e)
}

fn is_user_in_allowed_list(rule: &AccessRule, username: &str, email: &str) -> bool {
    if rule.allowed_users.is_empty() {
        return true;
    }
    let u = username.trim().to_lowercase();
    let e = email.trim().to_lowercase();
    rule.allowed_users.contains(&u) || rule.allowed_users.contains(&e)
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

    /// Check whether `username`/`email` is permitted to edit/manage the access rule on `path`.
    /// Only the Lock Owner or the Super Admin can modify an existing restriction/password.
    /// Any Admin can set a new rule on an unrestricted item.
    pub fn can_user_manage(
        &self,
        path: &str,
        username: &str,
        email: &str,
        is_admin: bool,
    ) -> Result<(), String> {
        let super_adm = is_super_admin(username, email);
        if super_adm {
            return Ok(());
        }
        if !is_admin {
            return Err("Only an Admin or the Super Admin can manage access permissions.".into());
        }
        let guard = self.rules.lock().unwrap();
        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                let is_owner = is_rule_owner(r, username, email);
                if !is_owner {
                    let owner_label = if r.set_by.is_empty() {
                        "another Admin"
                    } else {
                        &r.set_by
                    };
                    return Err(format!(
                        "This item is locked by '{}'. Only '{}' or the Super Admin can change its restrictions or password.",
                        owner_label, owner_label
                    ));
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_rule(
        &self,
        path: &str,
        allowed_users: Vec<String>,
        new_password: Option<String>,
        clear_password: bool,
        actor: &str,
        actor_email: &str,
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
        let existing = guard.get(&key);
        let existing_hash = existing.and_then(|r| r.password_hash.clone());
        let existing_enc = existing.and_then(|r| r.password_enc.clone());
        let existing_owner = existing.map(|r| r.set_by.clone()).filter(|s| !s.is_empty());
        let existing_owner_email = existing
            .map(|r| r.set_by_email.clone())
            .filter(|s| !s.is_empty());

        let (password_hash, password_enc) = if clear_password {
            (None, None)
        } else if let Some(pw) = new_password.filter(|s| !s.is_empty()) {
            (Some(hash_password(&pw)), Some(encrypt_password(&pw)))
        } else {
            (existing_hash.clone(), existing_enc)
        };

        let rule = AccessRule {
            allowed_users: clean_users,
            password_hash,
            password_enc,
            set_by: existing_owner.unwrap_or_else(|| actor.to_string()),
            set_by_email: existing_owner_email.unwrap_or_else(|| actor_email.to_string()),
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

    pub fn get_info(
        &self,
        path: &str,
        user_id: &str,
        username: &str,
        email: &str,
        is_admin: bool,
    ) -> PublicAccessInfo {
        let key = norm_key(path);
        let super_adm = is_super_admin(username, email);
        let guard = self.rules.lock().unwrap();
        let unlocked_set = self.unlocked.lock().unwrap();

        let direct = guard.get(&key);
        let mut allowed_users = direct
            .map(|r| r.allowed_users.clone())
            .unwrap_or_default();
        let mut has_password = direct.and_then(|r| r.password_hash.as_ref()).is_some();
        let mut is_restricted = !allowed_users.is_empty();
        let mut locked_by_path: Option<String> = None;
        let mut locked_by_user: Option<String> = direct
            .map(|r| r.set_by.clone())
            .filter(|s| !s.is_empty());
        let mut can_manage = super_adm || is_admin;
        let mut can_reveal_password = false;

        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                let is_owner = is_rule_owner(r, username, email);
                let in_allowed = is_user_in_allowed_list(r, username, email);

                if !super_adm && !is_owner {
                    can_manage = false;
                }
                if !r.allowed_users.is_empty() && allowed_users.is_empty() {
                    allowed_users = r.allowed_users.clone();
                    is_restricted = true;
                }
                if r.password_hash.is_some() {
                    has_password = true;
                    if locked_by_path.is_none() {
                        locked_by_path = Some(anc.clone());
                        locked_by_user = if r.set_by.is_empty() {
                            None
                        } else {
                            Some(r.set_by.clone())
                        };
                    }
                    // Reveal allowed for Lock Owner, Super Admin, or users explicitly listed in allowed_users
                    if (super_adm || is_owner || (!r.allowed_users.is_empty() && in_allowed))
                        && r.password_enc.is_some()
                    {
                        can_reveal_password = true;
                    }
                }
            }
        }

        let unlocked = super_adm
            || !has_password
            || locked_by_path
                .as_deref()
                .map(|lp| {
                    let is_own = guard
                        .get(lp)
                        .map(|r| is_rule_owner(r, username, email))
                        .unwrap_or(false);
                    is_own || unlocked_set.contains(&(user_id.to_string(), lp.to_string()))
                })
                .unwrap_or(true);

        PublicAccessInfo {
            path: key,
            allowed_users,
            has_password,
            is_restricted,
            locked_by_path,
            locked_by_user,
            can_manage,
            can_reveal_password,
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
        let super_adm = is_super_admin(username, email);
        let guard = self.rules.lock().unwrap();
        let unlocked_set = self.unlocked.lock().unwrap();

        let mut is_restricted = false;
        let mut has_password = false;
        let mut locked_by_path: Option<String> = None;
        let mut locked_by_user: Option<String> = None;
        let mut can_manage = super_adm || is_admin;
        let mut can_reveal_password = false;

        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                let is_owner = is_rule_owner(r, username, email);
                let in_allowed = is_user_in_allowed_list(r, username, email);

                if !super_adm && !is_owner {
                    can_manage = false;
                }

                if !r.allowed_users.is_empty() {
                    is_restricted = true;
                    if !super_adm && !is_owner && !in_allowed {
                        let owner_label = if r.set_by.is_empty() {
                            "the owner"
                        } else {
                            &r.set_by
                        };
                        return AccessCheckResult {
                            allowed: false,
                            requires_password: false,
                            is_restricted: true,
                            has_password: r.password_hash.is_some(),
                            locked_by_path: Some(anc),
                            locked_by_user: Some(owner_label.to_string()),
                            can_manage: false,
                            can_reveal_password: false,
                            reason: format!(
                                "Access denied. Locked by '{}'. Only assigned users, the owner, or the Super Admin can open or download this item.",
                                owner_label
                            ),
                        };
                    }
                }

                if r.password_hash.is_some() {
                    has_password = true;
                    if locked_by_path.is_none() {
                        locked_by_path = Some(anc.clone());
                        locked_by_user = if r.set_by.is_empty() {
                            None
                        } else {
                            Some(r.set_by.clone())
                        };
                    }
                    if (super_adm || is_owner || (!r.allowed_users.is_empty() && in_allowed))
                        && r.password_enc.is_some()
                    {
                        can_reveal_password = true;
                    }
                    if !super_adm
                        && !is_owner
                        && !unlocked_set.contains(&(user_id.to_string(), anc.clone()))
                    {
                        return AccessCheckResult {
                            allowed: false,
                            requires_password: true,
                            is_restricted,
                            has_password: true,
                            locked_by_path: Some(anc),
                            locked_by_user,
                            can_manage,
                            can_reveal_password,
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
            locked_by_user,
            can_manage,
            can_reveal_password,
            reason: String::new(),
        }
    }

    pub fn unlock_with_password(
        &self,
        path: &str,
        user_id: &str,
        password: &str,
    ) -> Result<bool, String> {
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

    /// Reveal the stored password for a folder/file ONLY if caller is:
    /// - the Lock Owner
    /// - the Super Admin
    /// - explicitly listed in `allowed_users` for that rule
    pub fn reveal_password(
        &self,
        path: &str,
        username: &str,
        email: &str,
    ) -> Result<String, String> {
        let super_adm = is_super_admin(username, email);
        let guard = self.rules.lock().unwrap();
        for anc in ancestor_keys(path) {
            if let Some(r) = guard.get(&anc) {
                if r.password_hash.is_some() {
                    let is_owner = is_rule_owner(r, username, email);
                    let in_allowed = !r.allowed_users.is_empty()
                        && is_user_in_allowed_list(r, username, email);
                    if !super_adm && !is_owner && !in_allowed {
                        return Err("You are not authorized to view this password.".into());
                    }
                    if let Some(ref enc) = r.password_enc {
                        if let Some(plain) = decrypt_password(enc) {
                            return Ok(plain);
                        }
                    }
                    return Err("This password was saved before password-reveal was enabled. Ask the owner or Super Admin to re-save it.".into());
                }
            }
        }
        Err("No password is set on this item.".into())
    }

    pub fn all_summary(&self) -> HashMap<String, (bool, bool)> {
        let guard = self.rules.lock().unwrap();
        guard
            .iter()
            .map(|(k, r)| {
                (
                    k.clone(),
                    (!r.allowed_users.is_empty(), r.password_hash.is_some()),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_locked_acl_super_admin_and_password_reveal() {
        let dir = std::env::temp_dir().join(format!("dv_acl_test_{}", uuid::Uuid::new_v4()));
        let mgr = AccessControlManager::new(&dir);
        mgr.set_rule(
            "SecretFolder",
            vec!["alice".into()],
            Some("pass123".into()),
            false,
            "owner_admin",
            "owner@example.com",
        );

        // Unlisted regular user Bob is blocked
        let bob = mgr.check_access("SecretFolder/sub/file.pdf", "u-bob", "bob", "bob@x.com", false);
        assert!(!bob.allowed);
        assert!(!bob.can_manage);
        assert!(mgr.reveal_password("SecretFolder/sub/file.pdf", "bob", "bob@x.com").is_err());

        // Unlisted Admin Charlie is ALSO blocked (cannot bypass or edit!)
        let charlie = mgr.check_access("SecretFolder/sub/file.pdf", "u-c", "charlie", "c@x.com", true);
        assert!(!charlie.allowed);
        assert!(!charlie.can_manage);
        assert!(mgr.can_user_manage("SecretFolder", "charlie", "c@x.com", true).is_err());
        assert!(mgr.reveal_password("SecretFolder", "charlie", "c@x.com").is_err());

        // Lock Owner can manage, bypass, and reveal password
        let owner = mgr.check_access("SecretFolder/sub/file.pdf", "u-o", "owner_admin", "owner@example.com", true);
        assert!(owner.allowed);
        assert!(owner.can_manage);
        assert_eq!(mgr.reveal_password("SecretFolder", "owner_admin", "owner@example.com").unwrap(), "pass123");

        // Allowed user Alice needs password, and CAN reveal it to remember
        let alice = mgr.check_access("SecretFolder/sub/file.pdf", "u-alice", "alice", "a@x.com", false);
        assert!(!alice.allowed);
        assert!(alice.requires_password);
        assert!(alice.can_reveal_password);
        assert_eq!(mgr.reveal_password("SecretFolder/sub/file.pdf", "alice", "a@x.com").unwrap(), "pass123");

        // Right password unlocks parent rule for Alice
        assert!(mgr.unlock_with_password("SecretFolder/sub/file.pdf", "u-alice", "pass123").is_ok());
        assert!(mgr.check_access("SecretFolder/sub/file.pdf", "u-alice", "alice", "a@x.com", false).allowed);

        // Super Admin (Yousef) always has full access, manage & reveal rights
        let sa = mgr.check_access("SecretFolder/sub/file.pdf", "u-y", "Yousef", "yousefashraf970@gmail.com", true);
        assert!(sa.allowed);
        assert!(sa.can_manage);
        assert!(sa.can_reveal_password);
        assert!(mgr.can_user_manage("SecretFolder", "Yousef", "yousefashraf970@gmail.com", true).is_ok());
        assert_eq!(mgr.reveal_password("SecretFolder", "Yousef", "yousefashraf970@gmail.com").unwrap(), "pass123");

        let _ = fs::remove_dir_all(&dir);
    }
}
