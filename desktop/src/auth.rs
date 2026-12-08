use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub email: String,
    pub password_salt: String,
    pub password_hash: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicUser {
    pub id: String,
    pub username: String,
    pub email: String,
    pub created_at: String,
}

impl From<&UserRecord> for PublicUser {
    fn from(u: &UserRecord) -> Self {
        Self {
            id: u.id.clone(),
            username: u.username.clone(),
            email: u.email.clone(),
            created_at: u.created_at.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub token: String,
    pub user: PublicUser,
}

pub struct AuthManager {
    users_file: PathBuf,
    sessions: Mutex<HashMap<String, PublicUser>>,
    file_lock: Mutex<()>,
}

pub fn validate_signup_fields(
    username: &str,
    email: &str,
    password: &str,
) -> Result<(String, String), String> {
    let clean_user = username.trim();
    if clean_user.is_empty() {
        return Err("Please enter a username.".into());
    }
    let u_len = clean_user.chars().count();
    if !(3..=30).contains(&u_len) {
        return Err("Username must be between 3 and 30 characters.".into());
    }
    if clean_user.chars().any(|c| c.is_whitespace()) {
        return Err("Username cannot contain spaces. Use letters, numbers, '_', '-', or '.'.".into());
    }
    if !clean_user.chars().all(|c| {
        let is_arabic = (0x0600..=0x06FF).contains(&(c as u32));
        c.is_alphanumeric() || is_arabic || matches!(c, '_' | '-' | '.')
    }) {
        return Err("Username can only contain letters, numbers, '_', '-', and '.'.".into());
    }

    let clean_email = email.trim().to_lowercase();
    if clean_email.is_empty() {
        return Err("Please enter an email address.".into());
    }
    if clean_email.chars().any(|c| c.is_whitespace()) {
        return Err("Email address cannot contain spaces.".into());
    }
    let parts: Vec<&str> = clean_email.split('@').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err("Please enter a valid email address (e.g. name@example.com).".into());
    }
    let domain = parts[1];
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return Err("Please enter a valid email address (e.g. name@example.com).".into());
    }
    let tld = domain.rsplit('.').next().unwrap_or("");
    if !domain.contains('.') || tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err("Please enter a valid email address (e.g. name@example.com).".into());
    }

    if password.is_empty() {
        return Err("Please enter a password.".into());
    }
    if password.trim().is_empty() {
        return Err("Password cannot be only spaces.".into());
    }
    let p_len = password.chars().count();
    if p_len < 6 {
        return Err("Password must be at least 6 characters long.".into());
    }
    if p_len > 128 {
        return Err("Password is too long (maximum 128 characters).".into());
    }

    Ok((clean_user.to_string(), clean_email))
}

impl AuthManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        Self {
            users_file: app_data_dir.join("users.json"),
            sessions: Mutex::new(HashMap::new()),
            file_lock: Mutex::new(()),
        }
    }

    fn load_users(&self) -> Vec<UserRecord> {
        if !self.users_file.exists() {
            return Vec::new();
        }
        fs::read_to_string(&self.users_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<UserRecord>>(&s).ok())
            .unwrap_or_default()
    }

    fn save_users(&self, users: &[UserRecord]) -> Result<(), String> {
        if let Some(parent) = self.users_file.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed to create app_data dir: {e}"))?;
        }
        let json = serde_json::to_string_pretty(users)
            .map_err(|e| format!("Failed to serialize users: {e}"))?;
        fs::write(&self.users_file, json).map_err(|e| format!("Failed to save users: {e}"))
    }

    fn generate_hex(num_bytes: usize) -> String {
        let mut bytes = vec![0u8; num_bytes];
        rand::thread_rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    }

    fn hash_password(salt: &str, password: &str) -> String {
        let mut digest = Sha256::digest(format!("{salt}:{password}").as_bytes()).to_vec();
        for _ in 0..10_000 {
            let mut hasher = Sha256::new();
            hasher.update(&digest);
            hasher.update(salt.as_bytes());
            digest = hasher.finalize().to_vec();
        }
        hex::encode(digest)
    }

    pub fn sign_up(
        &self,
        username: &str,
        email: &str,
        password: &str,
    ) -> Result<AuthResponse, String> {
        let (username, email) = validate_signup_fields(username, email, password)?;

        let _guard = self.file_lock.lock().unwrap();
        let mut users = self.load_users();

        if users
            .iter()
            .any(|u| u.username.eq_ignore_ascii_case(&username))
        {
            return Err("This username already exists. Please choose another name.".into());
        }
        if users.iter().any(|u| u.email.eq_ignore_ascii_case(&email)) {
            return Err("This email is already used. Please write another email.".into());
        }

        let salt = Self::generate_hex(16);
        let password_hash = Self::hash_password(&salt, password);
        let record = UserRecord {
            id: Self::generate_hex(12),
            username,
            email,
            password_salt: salt,
            password_hash,
            created_at: Utc::now().to_rfc3339(),
        };

        let public_user = PublicUser::from(&record);
        users.push(record);
        self.save_users(&users)?;

        let token = Self::generate_hex(32);
        self.sessions
            .lock()
            .unwrap()
            .insert(token.clone(), public_user.clone());

        Ok(AuthResponse {
            token,
            user: public_user,
        })
    }

    pub fn sign_in(&self, identifier: &str, password: &str) -> Result<AuthResponse, String> {
        let ident = identifier.trim();
        if ident.is_empty() || password.is_empty() {
            return Err("Please enter your username/email and password.".into());
        }

        let _guard = self.file_lock.lock().unwrap();
        let users = self.load_users();

        let matched = users.iter().find(|u| {
            u.username.eq_ignore_ascii_case(ident) || u.email.eq_ignore_ascii_case(ident)
        });

        let user = match matched {
            Some(u) => u,
            None => return Err("Invalid username/email or password.".into()),
        };

        let computed = Self::hash_password(&user.password_salt, password);
        if computed != user.password_hash {
            return Err("Invalid username/email or password.".into());
        }

        let public_user = PublicUser::from(user);
        let token = Self::generate_hex(32);
        self.sessions
            .lock()
            .unwrap()
            .insert(token.clone(), public_user.clone());

        Ok(AuthResponse {
            token,
            user: public_user,
        })
    }

    pub fn get_session(&self, token: &str) -> Option<PublicUser> {
        self.sessions.lock().unwrap().get(token).cloned()
    }

    pub fn sign_out(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signup_signin_and_duplicate_checks() {
        let dir = std::env::temp_dir().join(format!(
            "file_retriever_auth_test_{}",
            AuthManager::generate_hex(6)
        ));
        let auth = AuthManager::new(&dir);

        let resp = auth.sign_up("yousef", "yousef@example.com", "secret123").unwrap();
        assert_eq!(resp.user.username, "yousef");
        assert!(auth.get_session(&resp.token).is_some());

        // Duplicate username / email rejected with clear messages
        let dup_u = auth.sign_up("Yousef", "other@example.com", "secret123").unwrap_err();
        assert!(dup_u.contains("username already exists"));
        let dup_e = auth.sign_up("other_user", "yousef@example.com", "secret123").unwrap_err();
        assert!(dup_e.contains("email is already used"));

        // Invalid fields rejected
        assert!(auth.sign_up("ab", "a@b.com", "secret123").is_err());
        assert!(auth.sign_up("bad name", "a@b.com", "secret123").is_err());
        assert!(auth.sign_up("good_name", "bad-email", "secret123").is_err());
        assert!(auth.sign_up("good_name", "a@b.com", "12345").is_err());

        // Sign in with username or email
        let s1 = auth.sign_in("yousef", "secret123").unwrap();
        assert_eq!(s1.user.email, "yousef@example.com");
        let s2 = auth.sign_in("yousef@example.com", "secret123").unwrap();
        assert_eq!(s2.user.username, "yousef");

        // Wrong password rejected
        assert!(auth.sign_in("yousef", "wrong").is_err());

        auth.sign_out(&s1.token);
        assert!(auth.get_session(&s1.token).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
