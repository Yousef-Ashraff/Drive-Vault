use chrono::{DateTime, Local, Utc};
use reqwest::blocking::{Body, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::auth::{validate_signup_fields, AuthResponse, PublicUser};
use crate::metadata::ActivityEvent;
use crate::progress::{ProgressGuard, ProgressTracker};
use crate::search::{normalize_text, score_candidate, RecentSearchEntry, SearchSuggestion};
use crate::storage::{
    build_storage_usage, format_size, hash_file, make_storage_breakdown,
    validate_folder_name, DeleteResult, DiffFileEntry, FileItem, FileUploadResult, FolderContents,
    FolderItem, FolderUploadInspection, FolderUploadResult, ItemMetadata, StorageBreakdown,
    StorageUsage,
};

pub const FOLDER_MARKER_NAME: &str = ".dvfolder";
pub const CANCELLED_ERR: &str = "__DV_CANCELLED__";

fn is_folder_marker(r: &SbFileRow) -> bool {
    (r.storage_key == "marker" || r.storage_key.starts_with("marker:"))
        && r.name == FOLDER_MARKER_NAME
}

fn split_folder_rel(folder_path: &str) -> (String, String) {
    let trimmed = folder_path.trim().replace('\\', "/");
    let trimmed = trimmed.trim_matches('/');
    if let Some((root, sub)) = trimmed.split_once('/') {
        (root.to_string(), sub.trim_matches('/').to_string())
    } else {
        (trimmed.to_string(), String::new())
    }
}

#[derive(Debug, Clone)]
pub struct SupabaseConfig {
    pub url: String,
    pub anon_key: String,
    pub bucket: String,
    pub storage_provider: String, // "supabase" | "gdrive"
    pub storage_limit_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct SupabaseSession {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    pub user: PublicUser,
}

#[derive(Debug, Clone, Default)]
struct GDriveAccountInfo {
    id: String,
    label: String,
    root_folder_name: String,
    account_name: String,
    account_email: String,
    used_bytes: u64,
    limit_bytes: u64,
    free_bytes: u64,
    removable: bool,
    ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageTarget {
    GDrive { account_id: String, file_id: String },
    Supabase { key: String },
}

pub fn parse_storage_key(storage_key: &str) -> StorageTarget {
    if let Some(rest) = storage_key.strip_prefix("gdrive:") {
        if let Some((acc_id, file_id)) = rest.split_once(':') {
            if !acc_id.is_empty() && !file_id.is_empty() {
                return StorageTarget::GDrive {
                    account_id: acc_id.to_string(),
                    file_id: file_id.to_string(),
                };
            }
        }
        return StorageTarget::GDrive {
            account_id: "1".to_string(),
            file_id: rest.to_string(),
        };
    }
    StorageTarget::Supabase {
        key: storage_key.to_string(),
    }
}

const SAFETY_BUFFER_BYTES: u64 = 5 * 1024 * 1024; // 5 MB safety headroom
const SUPABASE_FREE_MAX_FILE_BYTES: u64 = 50 * 1024 * 1024; // 50 MB Free plan cap
const UPLOAD_MAX_RETRIES: usize = 5;
const GDRIVE_CHUNK_BYTES: usize = 8 * 1024 * 1024; // 8 MB (multiple of 256 KiB)
const CHUNK_MAX_RETRIES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PoolTarget {
    GDrive { account_id: String, label: String },
    Supabase,
}

#[derive(Debug, Clone)]
struct PoolDrive {
    id: String,
    label: String,
    free_bytes: u64,
    available: bool,
}

#[derive(Debug, Clone)]
struct UploadPool {
    drives: Vec<PoolDrive>,
    supabase_free_bytes: u64,
    supabase_available: bool,
    supabase_max_file_bytes: Option<u64>,
    folder_affinity_drive: Option<String>,
}

impl UploadPool {
    fn ordered_targets(&self, file_size: u64) -> Vec<PoolTarget> {
        let needed = file_size.saturating_add(SAFETY_BUFFER_BYTES);
        let mut targets = Vec::new();

        // Option B: 1. Folder affinity Google Drive first (if available & has space)
        if let Some(ref aff_id) = self.folder_affinity_drive {
            if let Some(d) = self.drives.iter().find(|d| &d.id == aff_id) {
                if d.available && d.free_bytes >= needed {
                    targets.push(PoolTarget::GDrive {
                        account_id: d.id.clone(),
                        label: d.label.clone(),
                    });
                }
            }
        }

        // Option B: 2. Remaining Google Drive accounts with space
        for d in &self.drives {
            if Some(&d.id) == self.folder_affinity_drive.as_ref() {
                continue;
            }
            if d.available && d.free_bytes >= needed {
                targets.push(PoolTarget::GDrive {
                    account_id: d.id.clone(),
                    label: d.label.clone(),
                });
            }
        }

        // Option B: 3. Supabase Storage as final fallback
        let fits_sb_cap = self
            .supabase_max_file_bytes
            .map(|cap| file_size <= cap)
            .unwrap_or(true);
        if self.supabase_available && fits_sb_cap && self.supabase_free_bytes >= needed {
            targets.push(PoolTarget::Supabase);
        }

        targets
    }

    fn record_success(&mut self, target: &PoolTarget, file_size: u64) {
        match target {
            PoolTarget::GDrive { account_id, .. } => {
                if let Some(d) = self.drives.iter_mut().find(|d| &d.id == account_id) {
                    d.free_bytes = d.free_bytes.saturating_sub(file_size);
                }
                if self.folder_affinity_drive.is_none() {
                    self.folder_affinity_drive = Some(account_id.clone());
                }
            }
            PoolTarget::Supabase => {
                self.supabase_free_bytes = self.supabase_free_bytes.saturating_sub(file_size);
            }
        }
    }

    fn mark_unavailable(&mut self, target: &PoolTarget) {
        match target {
            PoolTarget::GDrive { account_id, .. } => {
                if let Some(d) = self.drives.iter_mut().find(|d| &d.id == account_id) {
                    d.available = false;
                }
            }
            PoolTarget::Supabase => {
                self.supabase_available = false;
            }
        }
    }

    fn first_available_drive_id(&self) -> Option<String> {
        self.drives
            .iter()
            .find(|d| d.available && d.free_bytes > SAFETY_BUFFER_BYTES)
            .map(|d| d.id.clone())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum UploadAttemptError {
    /// Account/storage out of space — mark this storage unavailable for the rest of this upload.
    QuotaFull(String),
    /// Single file rejected (e.g. > 50 MB Supabase cap) — skip this storage for THIS file only.
    FileTooLarge(String),
    /// Auth/config/non-retryable error on this storage — mark this storage unavailable.
    Permanent(String),
    /// Network, timeout, 429, 5xx, or Google 403 rate limit — retry with backoff.
    Transient(String),
    /// User pressed Cancel in the progress bar.
    Cancelled,
}

pub struct SupabaseBackend {
    pub config: SupabaseConfig,
    http: Client,
    upload_http: Client,
    sessions: Mutex<HashMap<String, SupabaseSession>>,
    gdrive_accounts: Mutex<Vec<GDriveAccountInfo>>,
    /// Drives currently being migrated & removed (excluded from new uploads & folder affinity).
    draining_drives: Mutex<std::collections::HashSet<String>>,
    /// Incoming bytes reserved on destination storages by active migrations (`gdrive:<id>` or `supabase`).
    reserved_bytes: Mutex<HashMap<String, u64>>,
}

#[derive(Debug, Deserialize)]
struct SbFolderRow {
    id: String,
    name: String,
    #[allow(dead_code)]
    normalized_name: String,
    #[serde(default)]
    storage_account_id: Option<String>,
    created_by: String,
    created_at: String,
    uploaded_by: Option<String>,
    uploaded_at: Option<String>,
    modified_by: String,
    modified_at: String,
    last_downloaded_by: Option<String>,
    last_downloaded_at: Option<String>,
    download_count: i64,
}

#[derive(Debug, Deserialize)]
struct SbFileRow {
    id: String,
    folder_id: String,
    name: String,
    relative_in_folder: String,
    #[allow(dead_code)]
    normalized_name: String,
    storage_key: String,
    extension: String,
    size_bytes: i64,
    sha256: String,
    created_by: String,
    created_at: String,
    uploaded_by: Option<String>,
    uploaded_at: Option<String>,
    modified_by: String,
    modified_at: String,
    last_downloaded_by: Option<String>,
    last_downloaded_at: Option<String>,
    download_count: i64,
}

#[derive(Debug, Deserialize)]
struct SbActivityRow {
    action: String,
    actor: String,
    details: String,
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct SbRecentRow {
    query: String,
    item_type: Option<String>,
    relative_path: Option<String>,
    searched_at: String,
}

#[derive(Debug, Deserialize)]
struct SbProfileRow {
    username: String,
    email: String,
    created_at: String,
}

#[derive(Debug, Serialize)]
struct EmptyObj {}

fn fmt_iso_ts(raw: &str) -> String {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| {
            let local: DateTime<Local> = dt.with_timezone(&Local);
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        })
        .unwrap_or_else(|_| raw.to_string())
}

fn fmt_opt_ts(raw: &Option<String>) -> String {
    raw.as_deref()
        .map(fmt_iso_ts)
        .unwrap_or_else(|| "—".to_string())
}

fn parse_supabase_error(body: &str, status: u16) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        for key in ["msg", "error_description", "message", "error", "details"] {
            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                if !s.trim().is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    if body.trim().is_empty() {
        format!("Supabase request failed (HTTP {status}).")
    } else {
        format!("Supabase error (HTTP {status}): {body}")
    }
}

fn make_storage_key(folder_id: &str, file_id: &str, ext: &str) -> String {
    let safe_ext: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    if safe_ext.is_empty() {
        format!("{folder_id}/{file_id}")
    } else {
        format!("{folder_id}/{file_id}.{safe_ext}")
    }
}

fn guess_content_type(file_name: &str) -> &'static str {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "txt" | "csv" | "log" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "zip" => "application/zip",
        "kmz" => "application/vnd.google-earth.kmz",
        "kml" => "application/vnd.google-earth.kml+xml",
        _ => "application/octet-stream",
    }
}

/// Load SUPABASE_URL / SUPABASE_ANON_KEY / SUPABASE_BUCKET from env vars or .env files.
pub fn load_supabase_config(project_root: &Path) -> Option<SupabaseConfig> {
    let mut env_map: HashMap<String, String> = HashMap::new();

    // Check .env next to project_root and current working dir
    let candidates = [
        project_root.join(".env"),
        PathBuf::from(".env"),
    ];
    for env_path in candidates {
        if let Ok(text) = fs::read_to_string(&env_path) {
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    let key = k.trim().to_string();
                    let val = v.trim().trim_matches(['"', '\'']).to_string();
                    if !val.is_empty() {
                        env_map.entry(key).or_insert(val);
                    }
                }
            }
        }
    }

    let get_val = |k: &str, embedded: Option<&'static str>| -> String {
        std::env::var(k)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| env_map.get(k).cloned())
            .or_else(|| embedded.map(|s| s.to_string()).filter(|s| !s.trim().is_empty()))
            .unwrap_or_default()
            .trim()
            .to_string()
    };

    let url = get_val("SUPABASE_URL", option_env!("DRIVE_VAULT_SUPABASE_URL"))
        .trim_end_matches('/')
        .to_string();
    let anon_key = get_val(
        "SUPABASE_ANON_KEY",
        option_env!("DRIVE_VAULT_SUPABASE_ANON_KEY"),
    );
    let bucket = {
        let b = get_val("SUPABASE_BUCKET", option_env!("DRIVE_VAULT_SUPABASE_BUCKET"));
        if b.is_empty() {
            "drive-vault".to_string()
        } else {
            b
        }
    };

    let storage_provider = {
        let p = get_val(
            "STORAGE_PROVIDER",
            option_env!("DRIVE_VAULT_STORAGE_PROVIDER"),
        )
        .to_lowercase();
        if p == "gdrive" {
            "gdrive".to_string()
        } else {
            "supabase".to_string()
        }
    };

    let limit_gb: f64 = get_val("STORAGE_LIMIT_GB", option_env!("DRIVE_VAULT_STORAGE_LIMIT_GB"))
        .parse::<f64>()
        .ok()
        .filter(|v| *v > 0.0 && v.is_finite())
        .unwrap_or(1.0);
    let storage_limit_bytes = (limit_gb * 1024.0 * 1024.0 * 1024.0).round() as u64;

    if url.starts_with("http") && !anon_key.is_empty() {
        Some(SupabaseConfig {
            url,
            anon_key,
            bucket,
            storage_provider,
            storage_limit_bytes,
        })
    } else {
        None
    }
}

impl SupabaseBackend {
    pub fn new(config: SupabaseConfig) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .build()
            .expect("Failed to initialize HTTP client");
        let upload_http = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(300))
            .build()
            .expect("Failed to initialize upload HTTP client");
        Self {
            config,
            http,
            upload_http,
            sessions: Mutex::new(HashMap::new()),
            gdrive_accounts: Mutex::new(Vec::new()),
            draining_drives: Mutex::new(std::collections::HashSet::new()),
            reserved_bytes: Mutex::new(HashMap::new()),
        }
    }

    fn begin_migration_reservations(
        &self,
        source_drive_id: &str,
        remaining_files: &[&crate::upload_queue::PendingMigrationFile],
    ) {
        self.draining_drives
            .lock()
            .unwrap()
            .insert(source_drive_id.to_string());
        let mut res = self.reserved_bytes.lock().unwrap();
        for mf in remaining_files {
            *res.entry(mf.target_storage.clone()).or_insert(0) += mf.size_bytes;
        }
    }

    fn release_file_reservation(&self, target_storage: &str, size_bytes: u64) {
        let mut res = self.reserved_bytes.lock().unwrap();
        if let Some(val) = res.get_mut(target_storage) {
            *val = val.saturating_sub(size_bytes);
            if *val == 0 {
                res.remove(target_storage);
            }
        }
    }

    fn end_migration_reservations(
        &self,
        source_drive_id: &str,
        files: &[crate::upload_queue::PendingMigrationFile],
    ) {
        self.draining_drives.lock().unwrap().remove(source_drive_id);
        let mut res = self.reserved_bytes.lock().unwrap();
        for mf in files {
            if let Some(val) = res.get_mut(&mf.target_storage) {
                *val = val.saturating_sub(mf.size_bytes);
                if *val == 0 {
                    res.remove(&mf.target_storage);
                }
            }
        }
    }

    fn get_reserved_for(&self, storage_id: &str) -> u64 {
        self.reserved_bytes
            .lock()
            .unwrap()
            .get(storage_id)
            .copied()
            .unwrap_or(0)
    }

    fn is_drive_draining(&self, account_id: &str) -> bool {
        self.draining_drives.lock().unwrap().contains(account_id)
    }

    // ---------- Auth ----------
    fn check_availability(&self, username: &str, email: &str) -> Result<(bool, bool), String> {
        let resp = self
            .http
            .post(format!(
                "{}/rest/v1/rpc/check_signup_availability",
                self.config.url
            ))
            .header("apikey", &self.config.anon_key)
            .json(&json!({
                "p_username": username,
                "p_email": email
            }))
            .send()
            .map_err(|e| format!("Network error connecting to Supabase: {e}"))?;

        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status == 404 {
            // Fallback if user hasn't run add_signup_check.sql yet: check username via get_email_by_username
            let u_rpc = self
                .http
                .post(format!(
                    "{}/rest/v1/rpc/get_email_by_username",
                    self.config.url
                ))
                .header("apikey", &self.config.anon_key)
                .json(&json!({ "p_username": username }))
                .send();
            let username_exists = match u_rpc {
                Ok(r) if r.status().is_success() => {
                    let body = r.text().unwrap_or_default();
                    serde_json::from_str::<Option<String>>(&body)
                        .ok()
                        .flatten()
                        .map(|s| !s.is_empty())
                        .unwrap_or(false)
                }
                _ => false,
            };
            return Ok((username_exists, false));
        }
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }

        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let username_exists = v
            .get("username_exists")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let email_exists = v
            .get("email_exists")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        Ok((username_exists, email_exists))
    }

    pub fn sign_up(
        &self,
        username: &str,
        email: &str,
        password: &str,
    ) -> Result<AuthResponse, String> {
        let (username, email) = validate_signup_fields(username, email, password)?;

        // Check username & email availability before calling Auth signup
        let (username_exists, email_exists) = self.check_availability(&username, &email)?;
        if username_exists {
            return Err("This username already exists. Please choose another name.".into());
        }
        if email_exists {
            return Err("This email is already used. Please write another email.".into());
        }

        let confirm_redirect = "https://yousef-ashraff.github.io/Drive-Vault/confirm-email.html";
        let resp = self
            .http
            .post(format!("{}/auth/v1/signup", self.config.url))
            .query(&[("redirect_to", confirm_redirect)])
            .header("apikey", &self.config.anon_key)
            .json(&json!({
                "email": email,
                "password": password,
                "data": { "username": username }
            }))
            .send()
            .map_err(|e| format!("Network error connecting to Supabase: {e}"))?;

        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            let raw_err = parse_supabase_error(&text, status);
            let lower = raw_err.to_lowercase();
            if lower.contains("already registered") || lower.contains("already been registered") {
                return Err("This email is already used. Please write another email.".into());
            }
            if lower.contains("database error saving new user") {
                return Err("This username already exists. Please choose another name.".into());
            }
            if lower.contains("rate limit") {
                return Err("Too many sign-up attempts. Please wait a minute and try again.".into());
            }
            return Err(raw_err);
        }

        let v: Value = serde_json::from_str(&text)
            .map_err(|_| "Unexpected response from Supabase Auth.".to_string())?;

        // Supabase returns empty identities array when email already exists and confirmation is enabled
        if let Some(identities) = v
            .pointer("/user/identities")
            .or_else(|| v.get("identities"))
            .and_then(|x| x.as_array())
        {
            if identities.is_empty() {
                return Err("This email is already used. Please write another email.".into());
            }
        }

        let access_token = match v.get("access_token").and_then(|x| x.as_str()) {
            Some(tok) if !tok.is_empty() => tok.to_string(),
            _ => {
                return Err(format!(
                    "Account created! We sent a confirmation link to {email}. Please check your inbox (and Spam folder), click the link to activate your account, then Sign In."
                ));
            }
        };

        let user_id = v
            .pointer("/user/id")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let created_at = v
            .pointer("/user/created_at")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();

        let public_user = PublicUser {
            id: user_id,
            username,
            email,
            created_at,
        };

        let refresh_token = v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let expires_at = v
            .get("expires_in")
            .and_then(|x| x.as_i64())
            .map(|sec| Utc::now().timestamp() + sec);

        self.sessions.lock().unwrap().insert(
            access_token.clone(),
            SupabaseSession {
                access_token: access_token.clone(),
                refresh_token,
                expires_at,
                user: public_user.clone(),
            },
        );

        Ok(AuthResponse {
            token: access_token,
            user: public_user,
        })
    }

    pub fn sign_in(&self, identifier: &str, password: &str) -> Result<AuthResponse, String> {
        let ident = identifier.trim();
        if ident.is_empty() || password.is_empty() {
            return Err("Please enter your username/email and password.".into());
        }

        let email = if ident.contains('@') {
            ident.to_lowercase()
        } else {
            // Resolve username -> email via SQL RPC
            let rpc = self
                .http
                .post(format!(
                    "{}/rest/v1/rpc/get_email_by_username",
                    self.config.url
                ))
                .header("apikey", &self.config.anon_key)
                .json(&json!({ "p_username": ident }))
                .send()
                .map_err(|e| format!("Network error connecting to Supabase: {e}"))?;
            let status = rpc.status().as_u16();
            let text = rpc.text().unwrap_or_default();
            if status >= 400 {
                return Err(parse_supabase_error(&text, status));
            }
            let resolved: Option<String> = serde_json::from_str(&text).unwrap_or(None);
            match resolved {
                Some(em) if !em.is_empty() => em,
                _ => return Err("Invalid username/email or password.".into()),
            }
        };

        let resp = self
            .http
            .post(format!(
                "{}/auth/v1/token?grant_type=password",
                self.config.url
            ))
            .header("apikey", &self.config.anon_key)
            .json(&json!({ "email": email, "password": password }))
            .send()
            .map_err(|e| format!("Network error connecting to Supabase: {e}"))?;

        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }

        let v: Value = serde_json::from_str(&text)
            .map_err(|_| "Unexpected response from Supabase Auth.".to_string())?;
        let access_token = v
            .get("access_token")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "Missing access token from Supabase.".to_string())?
            .to_string();
        let user_id = v
            .pointer("/user/id")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let fallback_username = v
            .pointer("/user/user_metadata/username")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| email.split('@').next().unwrap_or("user").to_string());
        let fallback_created = v
            .pointer("/user/created_at")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();

        // Fetch profile for canonical username if present
        let (username, final_email, created_at) = match self.rest_get::<Vec<SbProfileRow>>(
            &access_token,
            "profiles",
            &[("id", format!("eq.{user_id}")), ("select", "username,email,created_at".into())],
        ) {
            Ok(mut rows) if !rows.is_empty() => {
                let p = rows.remove(0);
                (p.username, p.email, p.created_at)
            }
            _ => (fallback_username, email, fallback_created),
        };

        let public_user = PublicUser {
            id: user_id,
            username,
            email: final_email,
            created_at,
        };

        let refresh_token = v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let expires_at = v
            .get("expires_in")
            .and_then(|x| x.as_i64())
            .map(|sec| Utc::now().timestamp() + sec);

        self.sessions.lock().unwrap().insert(
            access_token.clone(),
            SupabaseSession {
                access_token: access_token.clone(),
                refresh_token,
                expires_at,
                user: public_user.clone(),
            },
        );

        Ok(AuthResponse {
            token: access_token,
            user: public_user,
        })
    }

    pub fn get_session(&self, token: &str) -> Option<SupabaseSession> {
        let found = {
            let guard = self.sessions.lock().unwrap();
            if let Some(s) = guard.get(token) {
                Some((token.to_string(), s.clone()))
            } else {
                guard
                    .iter()
                    .find(|(_, s)| s.access_token == token)
                    .map(|(k, s)| (k.clone(), s.clone()))
            }
        }?;

        let (key, mut sess) = found;
        let now = Utc::now().timestamp();
        let needs_refresh = sess
            .expires_at
            .map(|exp| now + 120 >= exp)
            .unwrap_or(false);

        if needs_refresh {
            if let Some(ref rt) = sess.refresh_token {
                if let Ok(resp) = self
                    .http
                    .post(format!(
                        "{}/auth/v1/token?grant_type=refresh_token",
                        self.config.url
                    ))
                    .header("apikey", &self.config.anon_key)
                    .json(&json!({ "refresh_token": rt }))
                    .send()
                {
                    if resp.status().is_success() {
                        if let Ok(v) = resp.json::<Value>() {
                            if let Some(new_at) = v.get("access_token").and_then(|x| x.as_str()) {
                                if !new_at.is_empty() {
                                    sess.access_token = new_at.to_string();
                                    if let Some(new_rt) =
                                        v.get("refresh_token").and_then(|x| x.as_str())
                                    {
                                        if !new_rt.is_empty() {
                                            sess.refresh_token = Some(new_rt.to_string());
                                        }
                                    }
                                    if let Some(exp_in) =
                                        v.get("expires_in").and_then(|x| x.as_i64())
                                    {
                                        sess.expires_at = Some(Utc::now().timestamp() + exp_in);
                                    }
                                    self.sessions.lock().unwrap().insert(key, sess.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        Some(sess)
    }

    fn fresh_token(&self, token: &str) -> String {
        self.get_session(token)
            .map(|s| s.access_token)
            .unwrap_or_else(|| token.to_string())
    }

    pub fn sign_out(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
        let _ = self
            .http
            .post(format!("{}/auth/v1/logout", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&EmptyObj {})
            .send();
    }

    fn resolve_identifier_to_email(&self, identifier: &str) -> Result<String, String> {
        let ident = identifier.trim();
        if ident.is_empty() {
            return Err("Please enter your username or email.".into());
        }
        if ident.contains('@') {
            return Ok(ident.to_lowercase());
        }
        let rpc = self
            .http
            .post(format!(
                "{}/rest/v1/rpc/get_email_by_username",
                self.config.url
            ))
            .header("apikey", &self.config.anon_key)
            .json(&json!({ "p_username": ident }))
            .send()
            .map_err(|e| format!("Network error connecting to Supabase: {e}"))?;
        let status = rpc.status().as_u16();
        let text = rpc.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        let resolved: Option<String> = serde_json::from_str(&text).unwrap_or(None);
        resolved
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "No account found with that username.".to_string())
    }

    pub fn request_password_reset(&self, identifier: &str) -> Result<(String, String), String> {
        let email = self.resolve_identifier_to_email(identifier)?;
        let redirect_to = "https://yousef-ashraff.github.io/Drive-Vault/reset-password.html";
        let resp = self
            .http
            .post(format!("{}/auth/v1/recover", self.config.url))
            .query(&[("redirect_to", redirect_to)])
            .header("apikey", &self.config.anon_key)
            .json(&json!({ "email": email }))
            .send()
            .map_err(|e| format!("Network error requesting password reset: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            let err = parse_supabase_error(&text, status);
            if err.to_lowercase().contains("rate limit") {
                return Err("Too many reset requests. Please wait a minute and try again.".into());
            }
            return Err(err);
        }
        Ok((
            email.clone(),
            format!("Password reset email sent to {email}. Check your inbox (and Spam folder)."),
        ))
    }

    pub fn complete_password_reset(
        &self,
        identifier: &str,
        recovery_input: &str,
        new_password: &str,
    ) -> Result<String, String> {
        if new_password.trim().is_empty() || new_password.len() < 6 {
            return Err("New password must be at least 6 characters long.".into());
        }
        let raw = recovery_input.trim();
        if raw.is_empty() {
            return Err("Please paste the reset link or recovery code from your email.".into());
        }

        // 1. Check if the user pasted a redirect URL or raw JWT access_token
        let extracted_access_token = if let Some(idx) = raw.find("access_token=") {
            let after = &raw[idx + "access_token=".len()..];
            let end = after.find(['&', '#', ' ', '\n', '\r']).unwrap_or(after.len());
            let tok = after[..end].trim();
            if !tok.is_empty() {
                Some(tok.to_string())
            } else {
                None
            }
        } else if raw.starts_with("eyJ") && raw.matches('.').count() == 2 {
            Some(raw.to_string())
        } else {
            None
        };

        let access_token = if let Some(tok) = extracted_access_token {
            tok
        } else {
            // 2. Otherwise treat it as a 6-digit OTP recovery code
            let email = self.resolve_identifier_to_email(identifier)?;
            let verify_resp = self
                .http
                .post(format!("{}/auth/v1/verify", self.config.url))
                .header("apikey", &self.config.anon_key)
                .json(&json!({
                    "email": email,
                    "token": raw,
                    "type": "recovery"
                }))
                .send()
                .map_err(|e| format!("Network error verifying recovery code: {e}"))?;
            let v_status = verify_resp.status().as_u16();
            let v_text = verify_resp.text().unwrap_or_default();
            if v_status >= 400 {
                return Err(parse_supabase_error(&v_text, v_status));
            }
            let v_json: Value = serde_json::from_str(&v_text)
                .map_err(|_| "Unexpected response verifying recovery code.".to_string())?;
            v_json
                .get("access_token")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Recovery code was invalid or expired. Please request a new reset email."
                        .to_string()
                })?
        };

        // 3. Update the user's password with the recovery access token
        let upd_resp = self
            .http
            .put(format!("{}/auth/v1/user", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {access_token}"))
            .json(&json!({ "password": new_password }))
            .send()
            .map_err(|e| format!("Network error updating password: {e}"))?;
        let u_status = upd_resp.status().as_u16();
        let u_text = upd_resp.text().unwrap_or_default();
        if u_status >= 400 {
            return Err(parse_supabase_error(&u_text, u_status));
        }

        // Invalidate the temporary recovery session
        let _ = self
            .http
            .post(format!("{}/auth/v1/logout", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {access_token}"))
            .json(&EmptyObj {})
            .send();

        Ok("Password updated successfully! You can now sign in with your new password.".into())
    }

    pub fn resend_confirmation(&self, identifier: &str) -> Result<String, String> {
        let email = self.resolve_identifier_to_email(identifier)?;
        let confirm_redirect = "https://yousef-ashraff.github.io/Drive-Vault/confirm-email.html";
        let resp = self
            .http
            .post(format!("{}/auth/v1/resend", self.config.url))
            .query(&[("redirect_to", confirm_redirect)])
            .header("apikey", &self.config.anon_key)
            .json(&json!({
                "type": "signup",
                "email": email
            }))
            .send()
            .map_err(|e| format!("Network error resending confirmation email: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            let err = parse_supabase_error(&text, status);
            if err.to_lowercase().contains("rate limit") {
                return Err("Too many email requests. Please wait a minute and try again.".into());
            }
            return Err(err);
        }
        Ok(format!(
            "Confirmation email resent to {email}. Please check your inbox (and Spam folder)."
        ))
    }

    // ---------- REST & Storage helpers ----------
    fn rest_get<T: for<'de> Deserialize<'de>>(
        &self,
        token: &str,
        table: &str,
        params: &[(&str, String)],
    ) -> Result<T, String> {
        let resp = self
            .http
            .get(format!("{}/rest/v1/{table}", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .query(params)
            .send()
            .map_err(|e| format!("Supabase network error: {e}"))?;

        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<T>(&text)
            .map_err(|e| format!("Failed to parse Supabase response: {e}"))
    }

    fn rest_post<T: for<'de> Deserialize<'de>>(
        &self,
        token: &str,
        table: &str,
        body: &Value,
        prefer: &str,
    ) -> Result<T, String> {
        let resp = self
            .http
            .post(format!("{}/rest/v1/{table}", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .header("Prefer", prefer)
            .json(body)
            .send()
            .map_err(|e| format!("Supabase network error: {e}"))?;

        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<T>(&text)
            .map_err(|e| format!("Failed to parse Supabase response: {e}"))
    }

    fn rest_post_unit(
        &self,
        token: &str,
        table: &str,
        body: &Value,
        prefer: Option<&str>,
    ) -> Result<(), String> {
        let mut req = self
            .http
            .post(format!("{}/rest/v1/{table}", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(body);
        if let Some(p) = prefer {
            req = req.header("Prefer", p);
        }
        let resp = req
            .send()
            .map_err(|e| format!("Supabase network error: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        Ok(())
    }

    fn rest_patch(
        &self,
        token: &str,
        table: &str,
        params: &[(&str, String)],
        body: &Value,
    ) -> Result<(), String> {
        let resp = self
            .http
            .patch(format!("{}/rest/v1/{table}", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .query(params)
            .json(body)
            .send()
            .map_err(|e| format!("Supabase network error: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        Ok(())
    }

    fn rest_delete(
        &self,
        token: &str,
        table: &str,
        params: &[(&str, String)],
    ) -> Result<(), String> {
        let resp = self
            .http
            .delete(format!("{}/rest/v1/{table}", self.config.url))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .query(params)
            .send()
            .map_err(|e| format!("Supabase network error: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        Ok(())
    }

    fn gdrive_proxy_url(&self) -> String {
        format!("{}/functions/v1/gdrive-proxy", self.config.url)
    }

    fn parse_gdrive_account_json(v: &Value) -> GDriveAccountInfo {
        let id = v
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("1")
            .trim()
            .to_string();
        let root_folder_name = v
            .get("root_folder_name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let label = v
            .get("label")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let used_bytes = v.get("used_bytes").and_then(|x| x.as_u64()).unwrap_or(0);
        let limit_bytes = v
            .get("limit_bytes")
            .and_then(|x| x.as_u64())
            .unwrap_or(15 * 1024 * 1024 * 1024);
        let free_bytes = v
            .get("free_bytes")
            .and_then(|x| x.as_u64())
            .unwrap_or_else(|| limit_bytes.saturating_sub(used_bytes));
        let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
        let removable = v.get("removable").and_then(|x| x.as_bool()).unwrap_or(false);
        GDriveAccountInfo {
            id: if id.is_empty() { "1".into() } else { id },
            label: if !root_folder_name.is_empty() {
                root_folder_name.clone()
            } else if !label.is_empty() {
                label
            } else {
                "Google Drive".into()
            },
            root_folder_name,
            account_name: v
                .get("account_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            account_email: v
                .get("account_email")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            used_bytes,
            limit_bytes,
            free_bytes,
            removable,
            ok,
        }
    }

    fn fetch_gdrive_accounts(&self, token: &str, force_refresh: bool) -> Vec<GDriveAccountInfo> {
        if !force_refresh {
            let cached = self.gdrive_accounts.lock().unwrap().clone();
            if !cached.is_empty() {
                return cached;
            }
        }

        // Try new multi-account list-quotas endpoint first
        if let Ok(resp) = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "action": "list-quotas" }))
            .send()
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>() {
                    if let Some(arr) = v.get("accounts").and_then(|x| x.as_array()) {
                        let list: Vec<GDriveAccountInfo> =
                            arr.iter().map(Self::parse_gdrive_account_json).collect();
                        if !list.is_empty() {
                            *self.gdrive_accounts.lock().unwrap() = list.clone();
                            return list;
                        }
                    }
                }
            }
        }

        // Fallback for older single-account gdrive-proxy deployments
        if let Ok(resp) = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "action": "quota" }))
            .send()
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>() {
                    let info = Self::parse_gdrive_account_json(&v);
                    let list = vec![info];
                    *self.gdrive_accounts.lock().unwrap() = list.clone();
                    return list;
                }
            }
        }

        self.gdrive_accounts.lock().unwrap().clone()
    }

    fn find_cached_account(&self, token: &str, account_id: &str) -> GDriveAccountInfo {
        let accounts = self.fetch_gdrive_accounts(token, false);
        accounts
            .into_iter()
            .find(|a| a.id == account_id)
            .unwrap_or_else(|| GDriveAccountInfo {
                id: account_id.to_string(),
                label: format!("Google Drive #{account_id}"),
                ..Default::default()
            })
    }

    fn format_gdrive_label(&self, info: &GDriveAccountInfo) -> String {
        let mut parts = Vec::new();
        if !info.root_folder_name.is_empty() {
            parts.push(info.root_folder_name.clone());
        } else if !info.label.is_empty() && info.label != "Google Drive" {
            parts.push(info.label.clone());
        }
        if !info.account_name.is_empty() && !info.account_email.is_empty() {
            parts.push(format!("{} <{}>", info.account_name, info.account_email));
        } else if !info.account_email.is_empty() {
            parts.push(info.account_email.clone());
        } else if !info.account_name.is_empty() {
            parts.push(info.account_name.clone());
        }
        if parts.is_empty() {
            format!("Google Drive #{}", info.id)
        } else {
            format!("Google Drive ({})", parts.join(" — "))
        }
    }

    fn format_gdrive_path(&self, info: &GDriveAccountInfo, rel: &str) -> String {
        let root = if !info.root_folder_name.is_empty() {
            info.root_folder_name.as_str()
        } else if !info.label.is_empty() {
            info.label.as_str()
        } else {
            ""
        };
        if root.is_empty() {
            format!("Google Drive #{} / {rel}", info.id)
        } else {
            format!("Google Drive / {root} / {rel}")
        }
    }

    fn detect_folder_affinity(existing_files: &[SbFileRow]) -> Option<String> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for f in existing_files {
            if let StorageTarget::GDrive { account_id, .. } = parse_storage_key(&f.storage_key) {
                *counts.entry(account_id).or_insert(0) += 1;
            }
        }
        counts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(id, _)| id)
    }

    fn prefetch_upload_pool(
        &self,
        token: &str,
        folder_affinity_drive: Option<String>,
    ) -> UploadPool {
        let all_files = self.fetch_all_files(token).unwrap_or_default();
        let sb_used: u64 = all_files
            .iter()
            .filter(|f| matches!(parse_storage_key(&f.storage_key), StorageTarget::Supabase { .. }))
            .map(|f| f.size_bytes.max(0) as u64)
            .sum();
        let sb_reserved = self.get_reserved_for("supabase");
        let sb_free = self
            .config
            .storage_limit_bytes
            .saturating_sub(sb_used)
            .saturating_sub(sb_reserved);
        let sb_max_file = if self.config.storage_limit_bytes <= 2 * 1024 * 1024 * 1024 {
            Some(SUPABASE_FREE_MAX_FILE_BYTES)
        } else {
            None
        };

        let hidden_drives = self.get_hidden_drive_ids(token);
        let draining_snap: std::collections::HashSet<String> =
            self.draining_drives.lock().unwrap().clone();
        let affinity_filtered = folder_affinity_drive.filter(|aid| {
            !hidden_drives.iter().any(|h| h == aid) && !draining_snap.contains(aid)
        });

        let drives = if self.config.storage_provider == "gdrive" {
            self.fetch_gdrive_accounts(token, true)
                .into_iter()
                .filter(|a| {
                    !hidden_drives.iter().any(|h| h == &a.id) && !draining_snap.contains(&a.id)
                })
                .map(|a| {
                    let display = if !a.root_folder_name.is_empty() {
                        format!("Google Drive #{} ({})", a.id, a.root_folder_name)
                    } else {
                        format!("Google Drive #{}", a.id)
                    };
                    let res_b = self.get_reserved_for(&format!("gdrive:{}", a.id));
                    PoolDrive {
                        id: a.id,
                        label: display,
                        free_bytes: a.free_bytes.saturating_sub(res_b),
                        available: a.ok,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        UploadPool {
            drives,
            supabase_free_bytes: sb_free,
            supabase_available: true,
            supabase_max_file_bytes: sb_max_file,
            folder_affinity_drive: affinity_filtered,
        }
    }

    fn gdrive_ensure_folder(
        &self,
        token: &str,
        account_id: &str,
        folder_path: &str,
    ) -> Result<(), String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "create-folder",
                "account_id": account_id,
                "folder_path": folder_path
            }))
            .send()
            .map_err(|e| format!("Google Drive folder sync error: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        Ok(())
    }

    fn gdrive_delete_folder(
        &self,
        token: &str,
        account_id: &str,
        folder_name: &str,
        only_if_empty: bool,
    ) {
        let _ = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "delete-folder",
                "account_id": account_id,
                "folder_name": folder_name,
                "only_if_empty": only_if_empty
            }))
            .send();
    }

    fn cleanup_empty_folder_on_other_drives(
        &self,
        token: &str,
        folder_name: &str,
        keep_account_id: Option<&str>,
    ) {
        let accounts = self.fetch_gdrive_accounts(token, false);
        for acc in accounts {
            if Some(acc.id.as_str()) == keep_account_id {
                continue;
            }
            self.gdrive_delete_folder(token, &acc.id, folder_name, true);
        }
    }

    fn classify_http_error(status: u16, msg: String) -> UploadAttemptError {
        let lower = msg.to_lowercase();
        if status == 507
            || lower.contains("storagequotaexceeded")
            || lower.contains("insufficientstorage")
        {
            return UploadAttemptError::QuotaFull(msg);
        }
        if status == 413
            || lower.contains("payload too large")
            || lower.contains("maximum allowed size")
        {
            return UploadAttemptError::FileTooLarge(msg);
        }
        let is_rate_limit = status == 429
            || lower.contains("userratelimitexceeded")
            || lower.contains("ratelimitexceeded")
            || lower.contains("backenderror")
            || lower.contains("quotaexceeded");
        if is_rate_limit || status >= 500 || status == 408 {
            return UploadAttemptError::Transient(msg);
        }
        if status == 400
            || status == 401
            || status == 403
            || status == 404
            || lower.contains("invalid_grant")
        {
            return UploadAttemptError::Permanent(msg);
        }
        UploadAttemptError::Transient(msg)
    }

    fn parse_gdrive_range_end(range_header: &str) -> Option<u64> {
        // e.g. "bytes=0-8388607"
        let (_, span) = range_header.split_once('=')?;
        let (_, end_str) = span.split_once('-')?;
        end_str.trim().parse::<u64>().ok()
    }

    fn query_gdrive_upload_offset(
        &self,
        upload_url: &str,
        total_size: u64,
    ) -> Result<Result<String, u64>, UploadAttemptError> {
        let resp = self
            .http
            .put(upload_url)
            .header("Content-Length", "0")
            .header("Content-Range", format!("bytes */{total_size}"))
            .send()
            .map_err(|e| UploadAttemptError::Transient(format!("Resume check error: {e}")))?;
        let status = resp.status().as_u16();
        let range_hdr = resp
            .headers()
            .get("range")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let text = resp.text().unwrap_or_default();

        if status == 200 || status == 201 {
            let v: Value = serde_json::from_str(&text).map_err(|_| {
                UploadAttemptError::Transient("Unexpected response from Google Drive.".into())
            })?;
            let id = v.get("id").and_then(|x| x.as_str()).ok_or_else(|| {
                UploadAttemptError::Transient("Google Drive did not return a file ID.".into())
            })?;
            return Ok(Ok(id.to_string()));
        }
        if status == 308 {
            let next_offset = range_hdr
                .as_deref()
                .and_then(Self::parse_gdrive_range_end)
                .map(|end| end + 1)
                .unwrap_or(0);
            return Ok(Err(next_offset));
        }
        if status == 404 || status == 410 {
            return Err(UploadAttemptError::Transient(
                "Upload session expired; restarting file upload.".into(),
            ));
        }
        Err(Self::classify_http_error(
            status,
            format!("Google Drive resume check failed (HTTP {status}): {text}"),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn gdrive_upload_file_attempt(
        &self,
        token: &str,
        account_id: &str,
        local_path: &Path,
        file_name: &str,
        folder_path: &str,
        file_size: u64,
        target_label: &str,
        progress: &ProgressTracker,
        file_idx: usize,
        total_files: usize,
    ) -> Result<String, UploadAttemptError> {
        let content_type = guess_content_type(file_name);

        let init_resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "create-upload-url",
                "account_id": account_id,
                "file_name": file_name,
                "folder_path": folder_path,
                "content_type": content_type,
                "file_size": file_size
            }))
            .send()
            .map_err(|e| UploadAttemptError::Transient(format!("Connection error: {e}")))?;

        let init_status = init_resp.status().as_u16();
        let init_text = init_resp.text().unwrap_or_default();
        if init_status >= 400 {
            return Err(Self::classify_http_error(
                init_status,
                parse_supabase_error(&init_text, init_status),
            ));
        }

        let init_json: Value = serde_json::from_str(&init_text)
            .map_err(|_| UploadAttemptError::Transient("Invalid response from gdrive-proxy.".into()))?;
        let upload_url = init_json
            .get("upload_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                UploadAttemptError::Transient("Missing upload_url from gdrive-proxy.".into())
            })?
            .to_string();

        // Empty (0-byte) file: single empty PUT
        if file_size == 0 {
            let put_resp = self
                .upload_http
                .put(&upload_url)
                .header("Content-Type", content_type)
                .header("Content-Length", "0")
                .send()
                .map_err(|e| UploadAttemptError::Transient(format!("Upload connection error: {e}")))?;
            let put_status = put_resp.status().as_u16();
            let put_text = put_resp.text().unwrap_or_default();
            if put_status >= 400 {
                return Err(Self::classify_http_error(
                    put_status,
                    format!("Google Drive upload failed (HTTP {put_status}): {put_text}"),
                ));
            }
            let put_json: Value = serde_json::from_str(&put_text).map_err(|_| {
                UploadAttemptError::Transient("Unexpected response from Google Drive.".into())
            })?;
            let file_id = put_json.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
                UploadAttemptError::Transient("Google Drive did not return a file ID.".into())
            })?;
            return Ok(format!("gdrive:{account_id}:{file_id}"));
        }

        // Non-empty file: stream in 8 MB resumable chunks (low RAM, resumable per chunk)
        let mut file = File::open(local_path).map_err(|e| {
            UploadAttemptError::FileTooLarge(format!("Failed to open '{}': {e}", file_name))
        })?;
        let buf_len = (file_size as usize).min(GDRIVE_CHUNK_BYTES);
        let mut buf = vec![0u8; buf_len];
        let mut offset: u64 = 0;
        let total_mb = file_size as f64 / (1024.0 * 1024.0);

        while offset < file_size {
            if progress.is_cancelled() {
                return Err(UploadAttemptError::Cancelled);
            }
            if file_size > GDRIVE_CHUNK_BYTES as u64 {
                let sent_mb = offset as f64 / (1024.0 * 1024.0);
                progress.step(
                    file_idx,
                    total_files,
                    format!("{file_name} ({sent_mb:.1} / {total_mb:.1} MB) -> {target_label}"),
                );
            }

            let remaining = (file_size - offset) as usize;
            let want = remaining.min(GDRIVE_CHUNK_BYTES);
            file.seek(SeekFrom::Start(offset)).map_err(|e| {
                UploadAttemptError::FileTooLarge(format!("Seek failed on '{}': {e}", file_name))
            })?;

            let mut filled = 0usize;
            while filled < want {
                let n = file.read(&mut buf[filled..want]).map_err(|e| {
                    UploadAttemptError::FileTooLarge(format!("Read error on '{}': {e}", file_name))
                })?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                return Err(UploadAttemptError::Transient(format!(
                    "Unexpected EOF while reading '{}'.",
                    file_name
                )));
            }

            let chunk_end = offset + filled as u64 - 1;
            let content_range = format!("bytes {offset}-{chunk_end}/{file_size}");

            let mut chunk_attempt = 0usize;
            loop {
                chunk_attempt += 1;
                let put_res = self
                    .upload_http
                    .put(&upload_url)
                    .header("Content-Type", content_type)
                    .header("Content-Length", filled.to_string())
                    .header("Content-Range", &content_range)
                    .body(buf[..filled].to_vec())
                    .send();

                match put_res {
                    Ok(put_resp) => {
                        let put_status = put_resp.status().as_u16();
                        let range_hdr = put_resp
                            .headers()
                            .get("range")
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                        let put_text = put_resp.text().unwrap_or_default();

                        if put_status == 200 || put_status == 201 {
                            let put_json: Value =
                                serde_json::from_str(&put_text).map_err(|_| {
                                    UploadAttemptError::Transient(
                                        "Unexpected response from Google Drive.".into(),
                                    )
                                })?;
                            let file_id =
                                put_json.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
                                    UploadAttemptError::Transient(
                                        "Google Drive did not return a file ID.".into(),
                                    )
                                })?;
                            // Zero-overhead integrity check: verify Google Drive's reported final byte size
                            if let Some(remote_sz) = put_json
                                .get("size")
                                .and_then(|v| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()))
                            {
                                if remote_sz != file_size {
                                    let bad_key = format!("gdrive:{account_id}:{file_id}");
                                    let _ = self.storage_delete_keys(token, &[bad_key]);
                                    return Err(UploadAttemptError::Transient(format!(
                                        "Upload integrity mismatch for '{file_name}': expected {file_size} bytes, Google Drive stored {remote_sz} bytes. Retrying full file..."
                                    )));
                                }
                            }
                            return Ok(format!("gdrive:{account_id}:{file_id}"));
                        }
                        if put_status == 308 {
                            offset = range_hdr
                                .as_deref()
                                .and_then(Self::parse_gdrive_range_end)
                                .map(|end| end + 1)
                                .unwrap_or(chunk_end + 1);
                            break;
                        }
                        if put_status == 404 || put_status == 410 {
                            return Err(UploadAttemptError::Transient(
                                "Google Drive upload session expired.".into(),
                            ));
                        }

                        let classified = Self::classify_http_error(
                            put_status,
                            format!("Google Drive upload failed (HTTP {put_status}): {put_text}"),
                        );
                        match classified {
                            UploadAttemptError::Transient(_msg)
                                if chunk_attempt <= CHUNK_MAX_RETRIES =>
                            {
                                let wait_s = 1u64 << (chunk_attempt - 1);
                                progress.step(
                                    file_idx,
                                    total_files,
                                    format!(
                                        "Retrying chunk for '{file_name}' ({chunk_attempt}/{CHUNK_MAX_RETRIES}) in {wait_s}s..."
                                    ),
                                );
                                if progress.sleep_cancelable(wait_s) {
                                    return Err(UploadAttemptError::Cancelled);
                                }
                                if let Ok(status_res) =
                                    self.query_gdrive_upload_offset(&upload_url, file_size)
                                {
                                    match status_res {
                                        Ok(id) => return Ok(format!("gdrive:{account_id}:{id}")),
                                        Err(new_off) if new_off > offset => {
                                            offset = new_off;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            other => return Err(other),
                        }
                    }
                    Err(e) => {
                        if chunk_attempt <= CHUNK_MAX_RETRIES {
                            let wait_s = 1u64 << (chunk_attempt - 1);
                            progress.step(
                                file_idx,
                                total_files,
                                format!(
                                    "Network hiccup on '{file_name}' (chunk retry {chunk_attempt}/{CHUNK_MAX_RETRIES} in {wait_s}s)..."
                                ),
                            );
                            if progress.sleep_cancelable(wait_s) {
                                return Err(UploadAttemptError::Cancelled);
                            }
                            if let Ok(status_res) =
                                self.query_gdrive_upload_offset(&upload_url, file_size)
                            {
                                match status_res {
                                    Ok(id) => return Ok(format!("gdrive:{account_id}:{id}")),
                                    Err(new_off) if new_off > offset => {
                                        offset = new_off;
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        } else {
                            return Err(UploadAttemptError::Transient(format!(
                                "Upload connection error: {e}"
                            )));
                        }
                    }
                }
            }
        }

        Err(UploadAttemptError::Transient(
            "Google Drive upload ended without returning a file ID.".into(),
        ))
    }

    fn supabase_upload_file_attempt(
        &self,
        token: &str,
        storage_key: &str,
        local_path: &Path,
        file_name: &str,
        file_size: u64,
        progress: &ProgressTracker,
    ) -> Result<(), UploadAttemptError> {
        if progress.is_cancelled() {
            return Err(UploadAttemptError::Cancelled);
        }
        let file = File::open(local_path).map_err(|e| {
            UploadAttemptError::FileTooLarge(format!("Failed to read '{}': {e}", file_name))
        })?;
        let resp = self
            .upload_http
            .post(format!(
                "{}/storage/v1/object/{}/{}",
                self.config.url, self.config.bucket, storage_key
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", guess_content_type(file_name))
            .header("x-upsert", "true")
            .body(Body::sized(file, file_size))
            .send()
            .map_err(|e| UploadAttemptError::Transient(format!("Supabase connection error: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(Self::classify_http_error(
                status,
                parse_supabase_error(&text, status),
            ));
        }
        Ok(())
    }

    fn storage_download_bytes(&self, token: &str, storage_key: &str) -> Result<Vec<u8>, String> {
        match parse_storage_key(storage_key) {
            StorageTarget::GDrive { account_id, file_id } => {
                let resp = self
                    .http
                    .post(self.gdrive_proxy_url())
                    .header("apikey", &self.config.anon_key)
                    .header("Authorization", format!("Bearer {token}"))
                    .json(&json!({
                        "action": "download",
                        "account_id": account_id,
                        "file_id": file_id
                    }))
                    .send()
                    .map_err(|e| format!("Google Drive download network error: {e}"))?;
                let status = resp.status().as_u16();
                if status >= 400 {
                    let text = resp.text().unwrap_or_default();
                    return Err(parse_supabase_error(&text, status));
                }
                resp.bytes()
                    .map(|b| b.to_vec())
                    .map_err(|e| format!("Failed to read Google Drive bytes: {e}"))
            }
            StorageTarget::Supabase { key } => {
                let resp = self
                    .http
                    .get(format!(
                        "{}/storage/v1/object/{}/{}",
                        self.config.url, self.config.bucket, key
                    ))
                    .header("apikey", &self.config.anon_key)
                    .header("Authorization", format!("Bearer {token}"))
                    .send()
                    .map_err(|e| format!("Storage download network error: {e}"))?;
                let status = resp.status().as_u16();
                if status >= 400 {
                    let text = resp.text().unwrap_or_default();
                    return Err(parse_supabase_error(&text, status));
                }
                resp.bytes()
                    .map(|b| b.to_vec())
                    .map_err(|e| format!("Failed to read downloaded bytes: {e}"))
            }
        }
    }

    fn storage_delete_keys(&self, token: &str, keys: &[String]) {
        let dummy = ProgressTracker::new();
        let _ = self.storage_delete_keys_cancelable(token, keys, &dummy, "Removing files");
    }

    /// Delete cloud storage keys in small batches while updating progress (never stops early during rollback).
    fn storage_delete_keys_with_progress(
        &self,
        token: &str,
        keys: &[String],
        progress: &ProgressTracker,
        label: &str,
    ) {
        if keys.is_empty() {
            return;
        }
        let mut gdrive_items = Vec::new();
        let mut sb_keys = Vec::new();
        for k in keys {
            match parse_storage_key(k) {
                StorageTarget::GDrive { account_id, file_id } => {
                    gdrive_items.push(json!({
                        "account_id": account_id,
                        "file_id": file_id
                    }));
                }
                StorageTarget::Supabase { key } => sb_keys.push(key),
            }
        }
        let total = gdrive_items.len() + sb_keys.len();
        let mut done = 0usize;
        for chunk in gdrive_items.chunks(10) {
            progress.set_rollback_status(format!("{label} ({done}/{total})..."));
            let _ = self
                .http
                .post(self.gdrive_proxy_url())
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({ "action": "delete", "items": chunk }))
                .send();
            done += chunk.len();
        }
        for chunk in sb_keys.chunks(25) {
            progress.set_rollback_status(format!("{label} ({done}/{total})..."));
            let _ = self
                .http
                .delete(format!(
                    "{}/storage/v1/object/{}",
                    self.config.url, self.config.bucket
                ))
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({ "prefixes": chunk }))
                .send();
            done += chunk.len();
        }
    }

    /// Phase 1 of Soft-Delete: move Google Drive items to Trash (reversible) in batches of 10.
    /// Returns `(cancelled, trashed_items_so_far)`.
    fn gdrive_soft_trash_cancelable(
        &self,
        token: &str,
        keys: &[String],
        progress: &ProgressTracker,
        label: &str,
        del_queue: Option<(&crate::upload_queue::UploadQueueManager, &str)>,
    ) -> (bool, Vec<Value>) {
        let mut gdrive_items = Vec::new();
        for k in keys {
            if let StorageTarget::GDrive { account_id, file_id } = parse_storage_key(k) {
                gdrive_items.push(json!({
                    "account_id": account_id,
                    "file_id": file_id
                }));
            }
        }
        if gdrive_items.is_empty() {
            return (false, Vec::new());
        }
        let total = gdrive_items.len();
        let mut trashed = Vec::with_capacity(total);
        let mut done = 0usize;

        for chunk in gdrive_items.chunks(10) {
            if progress.is_cancelled() {
                return (true, trashed);
            }
            progress.step(
                done,
                total,
                format!("{label} ({done}/{total}) — Cancel restores everything..."),
            );
            let resp = self
                .http
                .post(self.gdrive_proxy_url())
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({ "action": "trash", "items": chunk }))
                .send();
            match resp {
                Ok(r) if r.status().is_success() => {
                    trashed.extend(chunk.iter().cloned());
                    if let Some((qm, job_id)) = del_queue {
                        let recorded: Vec<crate::upload_queue::PendingDeleteItem> = chunk
                            .iter()
                            .filter_map(|v| {
                                Some(crate::upload_queue::PendingDeleteItem {
                                    account_id: v.get("account_id")?.as_str()?.to_string(),
                                    file_id: v.get("file_id")?.as_str()?.to_string(),
                                })
                            })
                            .collect();
                        qm.append_delete_trashed(job_id, recorded);
                    }
                }
                _ => {
                    // Older gdrive-proxy without "trash" action — stop soft-trash phase cleanly
                    return (false, trashed);
                }
            }
            done += chunk.len();
        }
        (progress.is_cancelled(), trashed)
    }

    /// Quick cloud state check for recovery popups (shows if a friend modified/deleted the folder while offline).
    pub fn get_cloud_folder_state(&self, token: &str, folder_path: &str) -> Value {
        let (root_name, _) = split_folder_rel(folder_path);
        match self.find_folder_by_name(token, &root_name) {
            Ok(Some(folder)) => {
                let count = self
                    .fetch_folder_files_rows(token, &folder.id)
                    .map(|rows| rows.iter().filter(|r| !is_folder_marker(r)).count())
                    .unwrap_or(0);
                json!({
                    "exists": true,
                    "folder_name": folder.name,
                    "modified_by": folder.modified_by,
                    "modified_at": fmt_iso_ts(&folder.modified_at),
                    "modified_at_iso": folder.modified_at,
                    "file_count": count
                })
            }
            Ok(None) => json!({
                "exists": false,
                "folder_name": root_name
            }),
            Err(_) => json!({
                "exists": true,
                "folder_name": root_name,
                "unknown": true
            }),
        }
    }

    pub fn restore_deleted_job(
        &self,
        token: &str,
        job: &crate::upload_queue::PendingDeleteJob,
        queue: &crate::upload_queue::UploadQueueManager,
        progress: &ProgressTracker,
    ) -> Result<String, String> {
        let _guard = ProgressGuard::start(
            progress,
            "delete",
            format!("Restoring '{}' from Trash...", job.target_path),
            job.trashed_items.len(),
        );
        let items: Vec<Value> = job
            .trashed_items
            .iter()
            .map(|it| {
                json!({
                    "account_id": it.account_id,
                    "file_id": it.file_id
                })
            })
            .collect();
        self.gdrive_untrash_with_progress(
            token,
            &items,
            progress,
            &format!("Restoring '{}'", job.target_path),
        );
        queue.clear_delete();
        Ok(format!(
            "Restored {} trashed file(s) in '{}'.",
            items.len(),
            job.target_path
        ))
    }

    /// Restore previously trashed Google Drive items (`trashed: false`) when a delete is cancelled.
    fn gdrive_untrash_with_progress(
        &self,
        token: &str,
        items: &[Value],
        progress: &ProgressTracker,
        label: &str,
    ) {
        if items.is_empty() {
            return;
        }
        let total = items.len();
        let mut done = 0usize;
        for chunk in items.chunks(10) {
            progress.set_rollback_status(format!("{label} ({done}/{total})..."));
            let _ = self
                .http
                .post(self.gdrive_proxy_url())
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({ "action": "untrash", "items": chunk }))
                .send();
            done += chunk.len();
        }
    }

    fn storage_delete_keys_cancelable(
        &self,
        token: &str,
        keys: &[String],
        progress: &ProgressTracker,
        label: &str,
    ) -> bool {
        if keys.is_empty() {
            return false;
        }
        let mut gdrive_items = Vec::new();
        let mut sb_keys = Vec::new();
        for k in keys {
            match parse_storage_key(k) {
                StorageTarget::GDrive { account_id, file_id } => {
                    gdrive_items.push(json!({
                        "account_id": account_id,
                        "file_id": file_id
                    }));
                }
                StorageTarget::Supabase { key } => sb_keys.push(key),
            }
        }

        let total = gdrive_items.len() + sb_keys.len();
        let mut done = 0usize;

        for chunk in gdrive_items.chunks(10) {
            if progress.is_cancelled() {
                return true;
            }
            progress.step(
                done,
                total.max(1),
                format!("{label} ({done}/{total})..."),
            );
            let _ = self
                .http
                .post(self.gdrive_proxy_url())
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({
                    "action": "delete",
                    "items": chunk
                }))
                .send();
            done += chunk.len();
        }

        for chunk in sb_keys.chunks(25) {
            if progress.is_cancelled() {
                return true;
            }
            progress.step(
                done,
                total.max(1),
                format!("{label} ({done}/{total})..."),
            );
            let _ = self
                .http
                .delete(format!(
                    "{}/storage/v1/object/{}",
                    self.config.url, self.config.bucket
                ))
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({ "prefixes": chunk }))
                .send();
            done += chunk.len();
        }

        progress.is_cancelled()
    }

    fn log_activity(
        &self,
        token: &str,
        target_type: &str,
        target_id: &str,
        action: &str,
        actor: &str,
        details: &str,
    ) {
        let _ = self.rest_post_unit(
            token,
            "activity_log",
            &json!({
                "target_type": target_type,
                "target_id": target_id,
                "action": action,
                "actor": actor,
                "details": details
            }),
            None,
        );
    }

    fn fetch_all_folders(&self, token: &str) -> Result<Vec<SbFolderRow>, String> {
        self.rest_get(
            token,
            "folders",
            &[("select", "*".into()), ("order", "name.asc".into())],
        )
    }

    fn fetch_all_files(&self, token: &str) -> Result<Vec<SbFileRow>, String> {
        self.rest_get(
            token,
            "files",
            &[("select", "*".into()), ("order", "name.asc".into())],
        )
    }

    fn fetch_folder_files_rows(
        &self,
        token: &str,
        folder_id: &str,
    ) -> Result<Vec<SbFileRow>, String> {
        self.rest_get(
            token,
            "files",
            &[
                ("folder_id", format!("eq.{folder_id}")),
                ("select", "*".into()),
                ("order", "name.asc".into()),
            ],
        )
    }

    fn find_folder_by_name(&self, token: &str, name: &str) -> Result<Option<SbFolderRow>, String> {
        let norm = normalize_text(name);
        let mut rows: Vec<SbFolderRow> = self.rest_get(
            token,
            "folders",
            &[
                ("normalized_name", format!("eq.{norm}")),
                ("select", "*".into()),
                ("limit", "1".into()),
            ],
        )?;
        Ok(if rows.is_empty() {
            None
        } else {
            Some(rows.remove(0))
        })
    }

    fn file_row_to_item(&self, folder_name: &str, row: &SbFileRow) -> FileItem {
        let rel = format!("{folder_name}/{}", row.relative_in_folder);
        let size = row.size_bytes.max(0) as u64;
        FileItem {
            name: row.name.clone(),
            relative_path: rel,
            full_path: format!("supabase://{}/{}", self.config.bucket, row.storage_key),
            parent_folder: folder_name.to_string(),
            extension: row.extension.clone(),
            size_bytes: size,
            size_human: format_size(size),
            created_at: fmt_iso_ts(&row.created_at),
            modified_at: fmt_iso_ts(&row.modified_at),
            created_by: Some(row.created_by.clone()),
            uploaded_by: row.uploaded_by.clone(),
            modified_by: Some(row.modified_by.clone()),
        }
    }

    pub fn get_hidden_drive_ids(&self, token: &str) -> Vec<String> {
        let resp = self
            .http
            .get(format!(
                "{}/storage/v1/object/{}/_dv_system/hidden_drives.json",
                self.config.url, self.config.bucket
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .send();
        let Ok(r) = resp else {
            return Vec::new();
        };
        if !r.status().is_success() {
            return Vec::new();
        }
        r.json::<Vec<String>>().unwrap_or_default()
    }

    pub fn add_hidden_drive_id(&self, token: &str, account_id: &str) {
        let mut list = self.get_hidden_drive_ids(token);
        let id = account_id.trim().to_string();
        if !id.is_empty() && !list.iter().any(|x| x == &id) {
            list.push(id.clone());
            if let Ok(bytes) = serde_json::to_vec(&list) {
                match self
                    .http
                    .post(format!(
                        "{}/storage/v1/object/{}/_dv_system/hidden_drives.json",
                        self.config.url, self.config.bucket
                    ))
                    .header("apikey", &self.config.anon_key)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .header("x-upsert", "true")
                    .body(bytes)
                    .send()
                {
                    Ok(r) if r.status().is_success() => {
                        crate::logger::log("STORAGE", &format!("Saved hidden drive id '{id}'"));
                    }
                    Ok(r) => {
                        crate::logger::log(
                            "STORAGE",
                            &format!("Failed saving hidden drive id '{id}' (HTTP {})", r.status()),
                        );
                    }
                    Err(e) => {
                        crate::logger::log(
                            "STORAGE",
                            &format!("Network error saving hidden drive id '{id}': {e}"),
                        );
                    }
                }
            }
        }
    }

    // ---------- Per-Account Cloud Notifications (_dv_system/notifications_<uid>.json) ----------

    fn notifications_object_path(user_id: &str) -> String {
        let safe: String = user_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let key = if safe.is_empty() { "default" } else { &safe };
        format!("_dv_system/notifications_{key}.json")
    }

    pub fn list_notifications(&self, token: &str, user_id: &str) -> Vec<Value> {
        let obj = Self::notifications_object_path(user_id);
        let resp = self
            .http
            .get(format!(
                "{}/storage/v1/object/{}/{}",
                self.config.url, self.config.bucket, obj
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .send();
        let Ok(r) = resp else {
            return Vec::new();
        };
        if !r.status().is_success() {
            return Vec::new();
        }
        r.json::<Vec<Value>>().unwrap_or_default()
    }

    fn save_notifications(&self, token: &str, user_id: &str, list: &[Value]) -> Result<(), String> {
        let obj = Self::notifications_object_path(user_id);
        let bytes = serde_json::to_vec(list).map_err(|e| e.to_string())?;
        let resp = self
            .http
            .post(format!(
                "{}/storage/v1/object/{}/{}",
                self.config.url, self.config.bucket, obj
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("x-upsert", "true")
            .body(bytes)
            .send()
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Failed to save notifications (HTTP {})", resp.status()));
        }
        Ok(())
    }

    pub fn append_notification(
        &self,
        token: &str,
        user_id: &str,
        category: &str, // "completed" | "failed" | "cancelled" | "info"
        title: &str,
        message: &str,
    ) {
        let mut list = self.list_notifications(token, user_id);
        list.insert(
            0,
            json!({
                "id": Uuid::new_v4().to_string(),
                "category": category,
                "title": title,
                "message": message,
                "created_at": Utc::now().to_rfc3339(),
                "read": false
            }),
        );
        if list.len() > 200 {
            list.truncate(200);
        }
        let _ = self.save_notifications(token, user_id, &list);
    }

    pub fn mark_all_notifications_read(&self, token: &str, user_id: &str) -> Result<(), String> {
        let mut list = self.list_notifications(token, user_id);
        for item in list.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("read".to_string(), json!(true));
            }
        }
        self.save_notifications(token, user_id, &list)
    }

    pub fn clear_notifications(&self, token: &str, user_id: &str) -> Result<(), String> {
        self.save_notifications(token, user_id, &[])
    }

    /// Verify exact byte size and SHA-256 (when known) before accepting any video/file transfer.
    pub fn verify_bytes_integrity(
        bytes: &[u8],
        expected_size: u64,
        expected_sha256: &str,
        file_name: &str,
    ) -> Result<(), String> {
        use sha2::{Digest, Sha256};
        if expected_size > 0 && bytes.len() as u64 != expected_size {
            return Err(format!(
                "Integrity check failed for '{file_name}': expected {expected_size} bytes, got {} bytes.",
                bytes.len()
            ));
        }
        if !expected_sha256.trim().is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            let actual = hex::encode(hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
                return Err(format!(
                    "Integrity checksum mismatch for '{file_name}' (file may be incomplete or corrupted)."
                ));
            }
        }
        Ok(())
    }

    /// Plan removing a Google Drive account:
    /// - Checks total bytes used on `account_id` vs free space on all other active storages.
    /// - Prefers migrating everything to ONE storage if one fits all; otherwise SPREADS across all with free space.
    pub fn inspect_drive_removal(&self, token: &str, account_id: &str) -> Result<Value, String> {
        let target_id = account_id.trim();
        let all_files = self.fetch_all_files(token)?;
        let drive_files: Vec<&SbFileRow> = all_files
            .iter()
            .filter(|f| !is_folder_marker(f))
            .filter(|f| matches!(parse_storage_key(&f.storage_key), StorageTarget::GDrive { account_id: ref aid, .. } if aid == target_id))
            .collect();

        let used_bytes: u64 = drive_files.iter().map(|f| f.size_bytes.max(0) as u64).sum();
        let file_count = drive_files.len();

        let usage = self.get_storage_usage(token)?;
        let src_key = format!("gdrive:{target_id}");
        let src_label = usage
            .storages
            .iter()
            .find(|s| s.id == src_key)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| format!("Google Drive #{target_id}"));

        let others: Vec<&StorageBreakdown> = usage
            .storages
            .iter()
            .filter(|s| s.id != src_key)
            .collect();

        let total_other_free: u64 = others
            .iter()
            .map(|s| s.free_bytes.saturating_sub(SAFETY_BUFFER_BYTES))
            .sum();

        if file_count == 0 {
            return Ok(json!({
                "account_id": target_id,
                "label": src_label,
                "file_count": 0,
                "used_bytes": 0,
                "used_human": format_size(0),
                "total_other_free_bytes": total_other_free,
                "total_other_free_human": format_size(total_other_free),
                "can_migrate": true,
                "strategy": "empty",
                "targets": [],
                "message": format!("{src_label} has no files and can be removed safely.")
            }));
        }

        if total_other_free < used_bytes {
            return Ok(json!({
                "account_id": target_id,
                "label": src_label,
                "file_count": file_count,
                "used_bytes": used_bytes,
                "used_human": format_size(used_bytes),
                "total_other_free_bytes": total_other_free,
                "total_other_free_human": format_size(total_other_free),
                "can_migrate": false,
                "strategy": "insufficient_space",
                "targets": [],
                "message": format!(
                    "WARNING: Not enough free space on other storages ({} free vs {} needed for {file_count} file(s)). Removing {src_label} will permanently remove its data from Drive Vault.",
                    format_size(total_other_free),
                    format_size(used_bytes)
                )
            }));
        }

        // Single-target migration if ONE other storage fits everything
        if let Some(single) = others
            .iter()
            .find(|s| s.free_bytes.saturating_sub(SAFETY_BUFFER_BYTES) >= used_bytes)
        {
            return Ok(json!({
                "account_id": target_id,
                "label": src_label,
                "file_count": file_count,
                "used_bytes": used_bytes,
                "used_human": format_size(used_bytes),
                "total_other_free_bytes": total_other_free,
                "total_other_free_human": format_size(total_other_free),
                "can_migrate": true,
                "strategy": "single",
                "targets": [single.name],
                "message": format!(
                    "{src_label} has {file_count} file(s) ({}). All data will be migrated & verified onto {} before removal.",
                    format_size(used_bytes),
                    single.name
                )
            }));
        }

        // Spread across multiple storages
        let target_names: Vec<String> = others
            .iter()
            .filter(|s| s.free_bytes > SAFETY_BUFFER_BYTES)
            .map(|s| s.name.clone())
            .collect();
        Ok(json!({
            "account_id": target_id,
            "label": src_label,
            "file_count": file_count,
            "used_bytes": used_bytes,
            "used_human": format_size(used_bytes),
            "total_other_free_bytes": total_other_free,
            "total_other_free_human": format_size(total_other_free),
            "can_migrate": true,
            "strategy": "spread",
            "targets": target_names,
            "message": format!(
                "{src_label} has {file_count} file(s) ({}). No single storage fits everything, so files will be spread & verified across: {}.",
                format_size(used_bytes),
                target_names.join(", ")
            )
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn migrate_and_remove_drive(
        &self,
        token: &str,
        account_id: &str,
        migrate: bool,
        user_id: &str,
        queue: &crate::upload_queue::UploadQueueManager,
        progress: &ProgressTracker,
    ) -> Result<Value, String> {
        let target_id = account_id.trim().to_string();
        let all_files = self.fetch_all_files(token)?;
        let folders = self.fetch_all_folders(token)?;
        let folder_names: HashMap<String, String> = folders
            .into_iter()
            .map(|f| (f.id, f.name))
            .collect();

        let drive_files: Vec<SbFileRow> = all_files
            .into_iter()
            .filter(|f| !is_folder_marker(f))
            .filter(|f| matches!(parse_storage_key(&f.storage_key), StorageTarget::GDrive { account_id: ref aid, .. } if aid == &target_id))
            .collect();

        if !migrate || drive_files.is_empty() {
            if !migrate && !drive_files.is_empty() {
                let ids: Vec<String> = drive_files.iter().map(|f| f.id.clone()).collect();
                for chunk in ids.chunks(50) {
                    let _ = self.rest_delete(
                        token,
                        "files",
                        &[("id", format!("in.({})", chunk.join(",")))],
                    );
                }
            }
            let _ = self.admin_remove_gdrive(token, &target_id);
            self.add_hidden_drive_id(token, &target_id);
            self.gdrive_accounts.lock().unwrap().clear();
            return Ok(json!({
                "ok": true,
                "message": format!("Removed Google Drive #{target_id}.")
            }));
        }

        // Build target pool excluding source Drive
        let usage = self.get_storage_usage(token)?;
        let src_key = format!("gdrive:{target_id}");
        let mut pool_targets: Vec<(String, String, u64)> = usage
            .storages
            .iter()
            .filter(|s| s.id != src_key && s.free_bytes > SAFETY_BUFFER_BYTES)
            .map(|s| (s.id.clone(), s.name.clone(), s.free_bytes.saturating_sub(SAFETY_BUFFER_BYTES)))
            .collect();
        let total_bytes: u64 = drive_files.iter().map(|f| f.size_bytes.max(0) as u64).sum();

        // Single-target preference if one fits all
        let single_idx = pool_targets.iter().position(|(_, _, free)| *free >= total_bytes);
        let mut mig_entries = Vec::with_capacity(drive_files.len());
        for f in &drive_files {
            let sz = f.size_bytes.max(0) as u64;
            let chosen_id = if let Some(idx) = single_idx {
                pool_targets[idx].2 = pool_targets[idx].2.saturating_sub(sz);
                pool_targets[idx].0.clone()
            } else {
                let pos = pool_targets
                    .iter()
                    .position(|(_, _, free)| *free >= sz)
                    .ok_or_else(|| "Not enough free space to migrate all files.".to_string())?;
                pool_targets[pos].2 = pool_targets[pos].2.saturating_sub(sz);
                pool_targets[pos].0.clone()
            };
            let fname = folder_names
                .get(&f.folder_id)
                .cloned()
                .unwrap_or_else(|| "Migrated".into());
            mig_entries.push(crate::upload_queue::PendingMigrationFile {
                db_file_id: f.id.clone(),
                file_name: f.name.clone(),
                storage_key: f.storage_key.clone(),
                size_bytes: sz,
                sha256: f.sha256.clone(),
                folder_id: f.folder_id.clone(),
                folder_name: fname,
                rel_in_folder: f.relative_in_folder.clone(),
                target_storage: chosen_id,
            });
        }

        let job = queue.save_migration_for_user(
            user_id,
            &target_id,
            &format!("Google Drive #{target_id}"),
            mig_entries,
        );
        self.execute_migration_job(token, &job, user_id, queue, progress)
    }

    pub fn execute_migration_job(
        &self,
        token: &str,
        job: &crate::upload_queue::PendingMigrationJob,
        user_id: &str,
        queue: &crate::upload_queue::UploadQueueManager,
        progress: &ProgressTracker,
    ) -> Result<Value, String> {
        let total = job.files.len();
        progress.start(
            "migrate",
            format!("Migrating {} ({total} file(s))...", job.source_label),
            total,
        );

        let done_set: std::collections::HashSet<&str> = job
            .completed_file_ids
            .iter()
            .map(|s| s.as_str())
            .collect();

        // Mark source Drive as draining and reserve destination space for all remaining files
        let pending_refs: Vec<&crate::upload_queue::PendingMigrationFile> = job
            .files
            .iter()
            .filter(|mf| !done_set.contains(mf.db_file_id.as_str()))
            .collect();
        self.begin_migration_reservations(&job.source_account_id, &pending_refs);
        struct MigrationReservationGuard<'a> {
            sb: &'a SupabaseBackend,
            source_id: &'a str,
            files: &'a [crate::upload_queue::PendingMigrationFile],
        }
        impl Drop for MigrationReservationGuard<'_> {
            fn drop(&mut self) {
                self.sb.end_migration_reservations(self.source_id, self.files);
            }
        }
        let _res_guard = MigrationReservationGuard {
            sb: self,
            source_id: &job.source_account_id,
            files: &job.files,
        };

        let mut newly_copied_keys: Vec<String> = Vec::new();
        let mut migrated = 0usize;
        let mut cancelled = false;

        for (idx, mf) in job.files.iter().enumerate() {
            if progress.is_cancelled() {
                cancelled = true;
                break;
            }
            if done_set.contains(mf.db_file_id.as_str()) {
                progress.step(idx + 1, total, format!("Already migrated: {}", mf.file_name));
                continue;
            }
            progress.step(idx, total, format!("Downloading & verifying '{}'...", mf.file_name));
            let live_tok = self.fresh_token(token);
            let bytes = self.download_and_verify_with_retry(
                &live_tok,
                &mf.storage_key,
                mf.size_bytes,
                &mf.sha256,
                &mf.file_name,
                progress,
            )?;

            if progress.is_cancelled() {
                cancelled = true;
                break;
            }

            let tmp_path = std::env::temp_dir().join(format!(
                "dv_mig_{}_{}",
                Uuid::new_v4(),
                mf.file_name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_")
            ));
            fs::write(&tmp_path, &bytes)
                .map_err(|e| format!("Failed to stage '{}': {e}", mf.file_name))?;

            let ext = Path::new(&mf.file_name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
                .unwrap_or_default();
            let rel_parent = Path::new(&mf.rel_in_folder)
                .parent()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .replace('\\', "/");
            let gdrive_folder_path = if rel_parent.is_empty() {
                mf.folder_name.clone()
            } else {
                format!("{}/{}", mf.folder_name, rel_parent)
            };

            let up_res: Result<String, UploadAttemptError> =
                if let Some(dst_acc) = mf.target_storage.strip_prefix("gdrive:") {
                    self.gdrive_upload_file_attempt(
                        &live_tok,
                        dst_acc,
                        &tmp_path,
                        &mf.file_name,
                        &gdrive_folder_path,
                        mf.size_bytes,
                        &format!("Google Drive #{dst_acc}"),
                        progress,
                        idx,
                        total,
                    )
                } else {
                    let key = make_storage_key(&mf.folder_id, &mf.db_file_id, &ext);
                    self.supabase_upload_file_attempt(
                        &live_tok,
                        &key,
                        &tmp_path,
                        &mf.file_name,
                        mf.size_bytes,
                        progress,
                    )
                    .map(|()| key)
                };
            let _ = fs::remove_file(&tmp_path);

            let new_key = match up_res {
                Ok(k) => k,
                Err(UploadAttemptError::Cancelled) => {
                    cancelled = true;
                    break;
                }
                Err(e) => {
                    if !newly_copied_keys.is_empty() {
                        self.storage_delete_keys_with_progress(
                            &live_tok,
                            &newly_copied_keys,
                            progress,
                            "Rolling back copied files",
                        );
                    }
                    return Err(format!("Migration failed on '{}': {e:?}", mf.file_name));
                }
            };

            // Delete-during-migration guard: verify DB row still exists before swapping storage_key
            let still_exists = self
                .rest_get::<Vec<Value>>(
                    &live_tok,
                    "files",
                    &[
                        ("select", "id".into()),
                        ("id", format!("eq.{}", mf.db_file_id)),
                    ],
                )
                .map(|rows| !rows.is_empty())
                .unwrap_or(true);
            if !still_exists {
                // User deleted this file while it was copying — discard new copy so we never resurrect it!
                self.storage_delete_keys(&live_tok, &[new_key]);
                self.release_file_reservation(&mf.target_storage, mf.size_bytes);
                queue.mark_migration_file_completed(user_id, &job.id, &mf.db_file_id);
                progress.step(idx + 1, total, format!("Skipped deleted file: {}", mf.file_name));
                continue;
            }

            // Verify DB swap before deleting old copy!
            if let Err(e) = self.rest_patch(
                &live_tok,
                "files",
                &[("id", format!("eq.{}", mf.db_file_id))],
                &json!({ "storage_key": new_key }),
            ) {
                self.storage_delete_keys(&live_tok, &[new_key]);
                return Err(format!("Failed to update DB for '{}': {e}", mf.file_name));
            }
            // Safe to remove old copy now
            self.storage_delete_keys(&live_tok, &[mf.storage_key.clone()]);
            self.release_file_reservation(&mf.target_storage, mf.size_bytes);
            newly_copied_keys.push(new_key);
            queue.mark_migration_file_completed(user_id, &job.id, &mf.db_file_id);
            migrated += 1;
            progress.step(idx + 1, total, format!("Migrated & verified: {}", mf.file_name));
        }

        if cancelled {
            return Err(CANCELLED_ERR.to_string());
        }

        queue.clear_migration_for_user(user_id);
        let live_tok = self.fresh_token(token);
        let _ = self.admin_remove_gdrive(&live_tok, &job.source_account_id);
        self.add_hidden_drive_id(&live_tok, &job.source_account_id);
        self.gdrive_accounts.lock().unwrap().clear();

        Ok(json!({
            "ok": true,
            "migrated": migrated,
            "message": format!("Migrated & verified {migrated} file(s), then removed {}.", job.source_label)
        }))
    }

    pub fn get_storage_usage(&self, token: &str) -> Result<StorageUsage, String> {
        let folders = self.fetch_all_folders(token)?;
        let files = self.fetch_all_files(token)?;

        let mut sb_used_bytes: u64 = 0;
        let mut sb_file_count: usize = 0;
        let mut gd_counts: HashMap<String, usize> = HashMap::new();
        for f in &files {
            match parse_storage_key(&f.storage_key) {
                StorageTarget::GDrive { account_id, .. } => {
                    *gd_counts.entry(account_id).or_insert(0) += 1;
                }
                StorageTarget::Supabase { .. } => {
                    sb_file_count += 1;
                    sb_used_bytes += f.size_bytes.max(0) as u64;
                }
            }
        }

        let sb_active = self.config.storage_provider != "gdrive";
        let sb_breakdown = make_storage_breakdown(
            "supabase",
            format!("Supabase Storage ({})", self.config.bucket),
            format!("Bucket: {}", self.config.bucket),
            sb_active,
            sb_used_bytes,
            self.config.storage_limit_bytes,
            sb_file_count,
        );

        let mut storages: Vec<StorageBreakdown> = Vec::new();
        let mut gdrive_total_used: u64 = 0;
        let mut gdrive_total_limit: u64 = 0;
        let mut gdrive_first_label: Option<String> = None;
        let mut gdrive_ok_count: usize = 0;

        let hidden_drives = self.get_hidden_drive_ids(token);
        if self.config.storage_provider == "gdrive" || !gd_counts.is_empty() {
            let accounts = self.fetch_gdrive_accounts(token, true);
            for acc in &accounts {
                if !acc.ok || hidden_drives.iter().any(|h| h == &acc.id) {
                    continue;
                }
                gdrive_ok_count += 1;
                gdrive_total_used += acc.used_bytes;
                gdrive_total_limit += acc.limit_bytes;
                let file_count = gd_counts.get(&acc.id).copied().unwrap_or(0);
                let name = if !acc.root_folder_name.is_empty() {
                    if accounts.len() > 1 {
                        format!("Google Drive #{} ({})", acc.id, acc.root_folder_name)
                    } else {
                        format!("Google Drive ({})", acc.root_folder_name)
                    }
                } else {
                    format!("Google Drive #{}", acc.id)
                };
                if gdrive_first_label.is_none() {
                    gdrive_first_label = Some(name.clone());
                }
                let subtitle = if !acc.account_name.is_empty() && !acc.account_email.is_empty() {
                    format!("{} <{}>", acc.account_name, acc.account_email)
                } else if !acc.account_email.is_empty() {
                    acc.account_email.clone()
                } else {
                    "Connected Google Drive".into()
                };
                let draining = self.is_drive_draining(&acc.id);
                let reserved = self.get_reserved_for(&format!("gdrive:{}", acc.id));
                let effective_used = acc.used_bytes.saturating_add(reserved);
                let effective_free = acc.free_bytes.saturating_sub(reserved);
                let is_active = !sb_active && !draining && effective_free > SAFETY_BUFFER_BYTES;
                let mut bd = make_storage_breakdown(
                    format!("gdrive:{}", acc.id),
                    if draining { format!("{name} — Draining") } else { name },
                    if draining {
                        format!("{subtitle} (Migrating out — locked for new uploads)")
                    } else {
                        subtitle
                    },
                    is_active,
                    effective_used,
                    acc.limit_bytes,
                    file_count,
                );
                bd.removable = true;
                storages.push(bd);
            }
        }

        storages.push(sb_breakdown);

        if !sb_active && gdrive_ok_count > 0 {
            let combined_used = gdrive_total_used.saturating_add(sb_used_bytes);
            let combined_limit = gdrive_total_limit.saturating_add(self.config.storage_limit_bytes);
            let total_count = storages.len();
            let bar_label = format!("Cloud Storage ({total_count} storages)");
            return Ok(build_storage_usage(
                combined_used,
                combined_limit,
                files.len(),
                folders.len(),
                bar_label,
                storages,
            ));
        }

        Ok(build_storage_usage(
            sb_used_bytes,
            self.config.storage_limit_bytes,
            files.len(),
            folders.len(),
            "Supabase Storage".into(),
            storages,
        ))
    }

    // ---------- Admin Storage Management ----------
    pub fn get_admin_storage_status(&self, token: &str) -> Result<Value, String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "action": "admin-status" }))
            .send()
            .map_err(|e| format!("Network error checking admin status: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response from storage service: {e}"))
    }

    pub fn admin_add_gdrive(&self, token: &str, payload: &Value) -> Result<Value, String> {
        let mut body = payload.as_object().cloned().unwrap_or_default();
        body.insert("action".into(), Value::String("admin-add-drive".into()));
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&Value::Object(body))
            .send()
            .map_err(|e| format!("Network error adding Google Drive: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        self.gdrive_accounts.lock().unwrap().clear();
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response from storage service: {e}"))
    }

    pub fn admin_remove_gdrive(&self, token: &str, account_id: &str) -> Result<Value, String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "admin-remove-drive",
                "account_id": account_id.trim()
            }))
            .send()
            .map_err(|e| format!("Network error removing Google Drive: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        self.gdrive_accounts.lock().unwrap().clear();
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response from storage service: {e}"))
    }

    pub fn sync_from_gdrive(&self, token: &str) -> Result<Value, String> {
        if self.config.storage_provider != "gdrive" {
            return Ok(json!({
                "synced_folders": 0,
                "synced_files": 0,
                "accounts_checked": 0,
                "message": "Google Drive sync is not enabled."
            }));
        }
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "action": "sync-from-gdrive" }))
            .send()
            .map_err(|e| format!("Network error syncing Google Drive: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response from Google Drive sync: {e}"))
    }

    pub fn admin_list_members(&self, token: &str) -> Result<Value, String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "action": "admin-list-members" }))
            .send()
            .map_err(|e| format!("Network error loading members: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response loading members: {e}"))
    }

    pub fn admin_set_member_role(
        &self,
        token: &str,
        user_id: &str,
        is_admin: bool,
    ) -> Result<Value, String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "admin-set-role",
                "user_id": user_id.trim(),
                "is_admin": is_admin
            }))
            .send()
            .map_err(|e| format!("Network error updating member role: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response updating member role: {e}"))
    }

    pub fn admin_remove_member(&self, token: &str, user_id: &str) -> Result<Value, String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "admin-remove-member",
                "user_id": user_id.trim()
            }))
            .send()
            .map_err(|e| format!("Network error removing member: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid response removing member: {e}"))
    }

    /// Upload shared access-control JSON into Supabase Storage so all clients see the same rules.
    pub fn upload_access_rules_json(&self, token: &str, json_bytes: &[u8]) -> Result<(), String> {
        let resp = self
            .http
            .post(format!(
                "{}/storage/v1/object/{}/_dv_system/access_rules.json",
                self.config.url, self.config.bucket
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("x-upsert", "true")
            .body(json_bytes.to_vec())
            .send()
            .map_err(|e| format!("Network error saving access rules: {e}"))?;
        let status = resp.status().as_u16();
        if status >= 400 {
            let text = resp.text().unwrap_or_default();
            return Err(parse_supabase_error(&text, status));
        }
        Ok(())
    }

    /// Download shared access-control JSON from Supabase Storage (if present).
    pub fn download_access_rules_json(&self, token: &str) -> Option<String> {
        let resp = self
            .http
            .get(format!(
                "{}/storage/v1/object/{}/_dv_system/access_rules.json",
                self.config.url, self.config.bucket
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.text().ok()
    }

    // ---------- Public Drive API ----------
    pub fn list_root_folders(&self, token: &str) -> Result<Vec<FolderItem>, String> {
        let folders = self.fetch_all_folders(token)?;
        let files = self.fetch_all_files(token)?;

        let mut stats: HashMap<String, (usize, u64)> = HashMap::new();
        for f in &files {
            if is_folder_marker(f) {
                continue;
            }
            let entry = stats.entry(f.folder_id.clone()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += f.size_bytes.max(0) as u64;
        }

        let mut items: Vec<FolderItem> = folders
            .into_iter()
            .map(|row| {
                let (count, bytes) = stats.get(&row.id).copied().unwrap_or((0, 0));
                FolderItem {
                    name: row.name.clone(),
                    relative_path: row.name.clone(),
                    full_path: format!("supabase://{}/{}", self.config.bucket, row.name),
                    file_count: count,
                    total_size_bytes: bytes,
                    total_size_human: format_size(bytes),
                    created_at: fmt_iso_ts(&row.created_at),
                    modified_at: fmt_iso_ts(&row.modified_at),
                    created_by: Some(row.created_by),
                    uploaded_by: row.uploaded_by,
                    modified_by: Some(row.modified_by),
                }
            })
            .collect();

        items.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(items)
    }

    pub fn list_folder_contents(
        &self,
        token: &str,
        folder_path: &str,
    ) -> Result<FolderContents, String> {
        let (root_name, sub_prefix) = split_folder_rel(folder_path);
        let folder = self
            .find_folder_by_name(token, &root_name)?
            .ok_or_else(|| format!("Folder '{}' not found.", root_name))?;
        let rows = self.fetch_folder_files_rows(token, &folder.id)?;

        let prefix_lower = if sub_prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", sub_prefix.to_lowercase())
        };

        // Map lower_sub_name -> (display_name, file_count, total_bytes, created_at, modified_at, created_by, uploaded_by, modified_by)
        let mut sub_map: BTreeMap<
            String,
            (
                String,
                usize,
                u64,
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            ),
        > = BTreeMap::new();
        let mut direct_files = Vec::new();

        for r in &rows {
            let rel_norm = r.relative_in_folder.replace('\\', "/");
            let rel_norm = rel_norm.trim_matches('/');
            let rel_lower = rel_norm.to_lowercase();

            if !prefix_lower.is_empty() && !rel_lower.starts_with(&prefix_lower) {
                continue;
            }
            let remainder = if prefix_lower.is_empty() {
                rel_norm
            } else {
                &rel_norm[prefix_lower.len()..]
            };
            if remainder.is_empty() {
                continue;
            }

            let is_marker = is_folder_marker(r);
            if let Some((child_dir, _rest)) = remainder.split_once('/') {
                let key = child_dir.to_lowercase();
                let entry = sub_map.entry(key).or_insert_with(|| {
                    (
                        child_dir.to_string(),
                        0,
                        0,
                        fmt_iso_ts(&r.created_at),
                        fmt_iso_ts(&r.modified_at),
                        Some(r.created_by.clone()),
                        r.uploaded_by.clone(),
                        Some(r.modified_by.clone()),
                    )
                });
                if !is_marker {
                    entry.1 += 1;
                    entry.2 += r.size_bytes.max(0) as u64;
                }
            } else if !is_marker {
                direct_files.push(self.file_row_to_item(&folder.name, r));
            }
        }

        let current_rel = if sub_prefix.is_empty() {
            folder.name.clone()
        } else {
            format!("{}/{}", folder.name, sub_prefix)
        };

        let mut subfolders: Vec<FolderItem> = sub_map
            .into_values()
            .map(
                |(name, count, bytes, created_at, modified_at, created_by, uploaded_by, modified_by)| {
                    let rel_path = format!("{current_rel}/{name}");
                    FolderItem {
                        name,
                        relative_path: rel_path.clone(),
                        full_path: format!("supabase://{}/{}", self.config.bucket, rel_path),
                        file_count: count,
                        total_size_bytes: bytes,
                        total_size_human: format_size(bytes),
                        created_at,
                        modified_at,
                        created_by,
                        uploaded_by,
                        modified_by,
                    }
                },
            )
            .collect();

        subfolders.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        direct_files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

        Ok(FolderContents {
            folder: current_rel,
            subfolders,
            files: direct_files,
        })
    }

    pub fn create_folder_at(
        &self,
        token: &str,
        parent_path: &str,
        folder_name: &str,
        actor: &str,
    ) -> Result<FolderItem, String> {
        // Support multi-segment path creation like "test1/test2/test3" or "test1\\test2\\test3"
        let normalized_input = folder_name.trim().replace('\\', "/");
        let segments: Vec<&str> = normalized_input
            .split('/')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            return Err("Folder name cannot be empty.".into());
        }
        if segments.len() > 1 {
            let mut cur_parent = parent_path
                .trim()
                .replace('\\', "/")
                .trim_matches('/')
                .to_string();
            let mut last_item: Option<FolderItem> = None;
            for (idx, seg) in segments.iter().enumerate() {
                let clean_seg = validate_folder_name(seg)?;
                let is_last = idx + 1 == segments.len();
                match self.create_single_folder_at(token, &cur_parent, &clean_seg, actor) {
                    Ok(item) => {
                        cur_parent = item.relative_path.clone();
                        last_item = Some(item);
                    }
                    Err(e) if !is_last && e.contains("already exists") => {
                        cur_parent = if cur_parent.is_empty() {
                            clean_seg
                        } else {
                            format!("{cur_parent}/{clean_seg}")
                        };
                    }
                    Err(e) => return Err(e),
                }
            }
            return last_item.ok_or_else(|| "Folder path could not be created.".into());
        }
        self.create_single_folder_at(token, parent_path, segments[0], actor)
    }

    fn create_single_folder_at(
        &self,
        token: &str,
        parent_path: &str,
        folder_name: &str,
        actor: &str,
    ) -> Result<FolderItem, String> {
        let parent_trimmed = parent_path.trim().replace('\\', "/");
        let parent_trimmed = parent_trimmed.trim_matches('/');
        if parent_trimmed.is_empty() {
            return self.create_folder(token, folder_name, actor);
        }

        let clean = validate_folder_name(folder_name)?;
        let (root_name, sub_prefix) = split_folder_rel(parent_trimmed);
        let folder = self
            .find_folder_by_name(token, &root_name)?
            .ok_or_else(|| format!("Parent folder '{}' not found.", root_name))?;

        let rel_dir = if sub_prefix.is_empty() {
            clean.clone()
        } else {
            format!("{sub_prefix}/{clean}")
        };
        let marker_rel = format!("{rel_dir}/{FOLDER_MARKER_NAME}");

        // Check duplicate subfolder
        let existing_rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let check_prefix = format!("{}/", rel_dir.to_lowercase());
        if existing_rows.iter().any(|r| {
            r.relative_in_folder
                .replace('\\', "/")
                .to_lowercase()
                .starts_with(&check_prefix)
        }) {
            return Err(format!("Folder '{}' already exists here.", clean));
        }

        let now = Utc::now().to_rfc3339();
        let marker_id = Uuid::new_v4().to_string();
        self.rest_post_unit(
            token,
            "files",
            &json!({
                "id": marker_id,
                "folder_id": folder.id,
                "name": FOLDER_MARKER_NAME,
                "relative_in_folder": marker_rel,
                "normalized_name": normalize_text(FOLDER_MARKER_NAME),
                "storage_key": format!("marker:{marker_id}"),
                "extension": "",
                "size_bytes": 0,
                "sha256": "",
                "created_by": actor,
                "created_at": now,
                "uploaded_by": actor,
                "uploaded_at": now,
                "modified_by": actor,
                "modified_at": now
            }),
            None,
        )?;

        let gdrive_path = format!("{}/{}", folder.name, rel_dir);
        if self.config.storage_provider == "gdrive" {
            let drive_id = folder
                .storage_account_id
                .as_deref()
                .and_then(|s| s.strip_prefix("gdrive:"))
                .map(|s| s.to_string())
                .or_else(|| self.prefetch_upload_pool(token, None).first_available_drive_id());
            if let Some(did) = drive_id {
                let _ = self.gdrive_ensure_folder(token, &did, &gdrive_path);
            }
        }

        let rel_path = gdrive_path;
        Ok(FolderItem {
            name: clean,
            relative_path: rel_path.clone(),
            full_path: format!("supabase://{}/{}", self.config.bucket, rel_path),
            file_count: 0,
            total_size_bytes: 0,
            total_size_human: format_size(0),
            created_at: fmt_iso_ts(&now),
            modified_at: fmt_iso_ts(&now),
            created_by: Some(actor.to_string()),
            uploaded_by: None,
            modified_by: Some(actor.to_string()),
        })
    }

    #[allow(dead_code)]
    pub fn list_folder_files(&self, token: &str, folder_name: &str) -> Result<Vec<FileItem>, String> {
        let folder = self
            .find_folder_by_name(token, folder_name)?
            .ok_or_else(|| format!("Folder '{}' not found.", folder_name))?;
        let rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let mut items: Vec<FileItem> = rows
            .iter()
            .filter(|r| !is_folder_marker(r))
            .map(|r| self.file_row_to_item(&folder.name, r))
            .collect();
        items.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(items)
    }

    pub fn create_folder(
        &self,
        token: &str,
        folder_name: &str,
        actor: &str,
    ) -> Result<FolderItem, String> {
        let clean = validate_folder_name(folder_name)?;
        if let Some(ex) = self.find_folder_by_name(token, &clean)? {
            return Err(format!("Folder '{}' already exists.", ex.name));
        }

        let mut chosen_drive_id: Option<String> = None;
        let storage_account_id: String = if self.config.storage_provider == "gdrive" {
            let pool = self.prefetch_upload_pool(token, None);
            if let Some(drive_id) = pool.first_available_drive_id() {
                chosen_drive_id = Some(drive_id.clone());
                format!("gdrive:{drive_id}")
            } else {
                "supabase".into()
            }
        } else {
            "supabase".into()
        };

        let now = Utc::now().to_rfc3339();
        let mut created: Vec<SbFolderRow> = self.rest_post(
            token,
            "folders",
            &json!({
                "name": clean,
                "normalized_name": normalize_text(&clean),
                "storage_account_id": storage_account_id,
                "created_by": actor,
                "created_at": now,
                "modified_by": actor,
                "modified_at": now
            }),
            "return=representation",
        )?;

        let row = created
            .pop()
            .ok_or_else(|| "Failed to create folder in Supabase.".to_string())?;
        if let Some(ref drive_id) = chosen_drive_id {
            let _ = self.gdrive_ensure_folder(token, drive_id, &row.name);
        }
        self.log_activity(token, "folder", &row.id, "Created folder", actor, "Folder created");

        Ok(FolderItem {
            name: row.name.clone(),
            relative_path: row.name.clone(),
            full_path: format!("supabase://{}/{}", self.config.bucket, row.name),
            file_count: 0,
            total_size_bytes: 0,
            total_size_human: format_size(0),
            created_at: fmt_iso_ts(&row.created_at),
            modified_at: fmt_iso_ts(&row.modified_at),
            created_by: Some(row.created_by),
            uploaded_by: row.uploaded_by,
            modified_by: Some(row.modified_by),
        })
    }

    fn resolve_target(
        &self,
        token: &str,
        relative_path: &str,
    ) -> Result<(SbFolderRow, Option<SbFileRow>), String> {
        let trimmed = relative_path.trim().replace('\\', "/");
        let trimmed = trimmed.trim_matches('/');
        if trimmed.is_empty() {
            return Err("Invalid path.".into());
        }

        if let Some((folder_part, file_rel)) = trimmed.split_once('/') {
            let folder = self
                .find_folder_by_name(token, folder_part)?
                .ok_or_else(|| format!("Folder '{}' not found.", folder_part))?;
            let files = self.fetch_folder_files_rows(token, &folder.id)?;
            let target_lower = file_rel.to_lowercase();
            let file = files
                .into_iter()
                .find(|f| f.relative_in_folder.to_lowercase() == target_lower)
                .ok_or_else(|| format!("File '{}' not found.", relative_path))?;
            Ok((folder, Some(file)))
        } else {
            let folder = self
                .find_folder_by_name(token, trimmed)?
                .ok_or_else(|| format!("Folder '{}' not found.", trimmed))?;
            Ok((folder, None))
        }
    }

    fn fetch_activity(&self, token: &str, target_type: &str, target_id: &str) -> Vec<ActivityEvent> {
        let rows: Vec<SbActivityRow> = self
            .rest_get(
                token,
                "activity_log",
                &[
                    ("target_type", format!("eq.{target_type}")),
                    ("target_id", format!("eq.{target_id}")),
                    ("select", "action,actor,details,created_at".into()),
                    ("order", "created_at.desc".into()),
                    ("limit", "25".into()),
                ],
            )
            .unwrap_or_default();

        rows.into_iter()
            .map(|r| ActivityEvent {
                action: r.action,
                actor: r.actor,
                timestamp: fmt_iso_ts(&r.created_at),
                details: r.details,
            })
            .collect()
    }

    pub fn get_metadata(&self, token: &str, relative_path: &str) -> Result<ItemMetadata, String> {
        let (folder, file_opt) = self.resolve_target(token, relative_path)?;

        match file_opt {
            None => {
                let file_rows = self.fetch_folder_files_rows(token, &folder.id)?;
                let mut gdrive_ids: Vec<String> = Vec::new();
                let mut has_supabase = false;
                for r in &file_rows {
                    match parse_storage_key(&r.storage_key) {
                        StorageTarget::GDrive { account_id, .. } => {
                            if !gdrive_ids.contains(&account_id) {
                                gdrive_ids.push(account_id);
                            }
                        }
                        StorageTarget::Supabase { .. } => has_supabase = true,
                    }
                }

                let mut location_parts: Vec<String> = Vec::new();
                let mut path_parts: Vec<String> = Vec::new();

                if file_rows.is_empty() {
                    if let Some(ref sa_id) = folder.storage_account_id {
                        if let Some(gid) = sa_id.strip_prefix("gdrive:") {
                            let info = self.find_cached_account(token, gid);
                            location_parts.push(self.format_gdrive_label(&info));
                            path_parts.push(self.format_gdrive_path(&info, &folder.name));
                        } else {
                            location_parts
                                .push(format!("Supabase Storage ({})", self.config.bucket));
                            path_parts.push(format!(
                                "Supabase / {} / {}",
                                self.config.bucket, folder.name
                            ));
                        }
                    } else if self.config.storage_provider == "gdrive" {
                        let accounts = self.fetch_gdrive_accounts(token, false);
                        if let Some(acc) = accounts
                            .iter()
                            .find(|a| a.ok && a.free_bytes > SAFETY_BUFFER_BYTES)
                            .or_else(|| accounts.first())
                        {
                            location_parts.push(self.format_gdrive_label(acc));
                            path_parts.push(self.format_gdrive_path(acc, &folder.name));
                        } else {
                            location_parts
                                .push(format!("Supabase Storage ({})", self.config.bucket));
                            path_parts.push(format!(
                                "Supabase / {} / {}",
                                self.config.bucket, folder.name
                            ));
                        }
                    } else {
                        location_parts.push(format!("Supabase Storage ({})", self.config.bucket));
                        path_parts.push(format!(
                            "Supabase / {} / {}",
                            self.config.bucket, folder.name
                        ));
                    }
                } else {
                    for gid in &gdrive_ids {
                        let info = self.find_cached_account(token, gid);
                        location_parts.push(self.format_gdrive_label(&info));
                        path_parts.push(self.format_gdrive_path(&info, &folder.name));
                    }
                    if has_supabase || gdrive_ids.is_empty() {
                        location_parts.push(format!("Supabase Storage ({})", self.config.bucket));
                        path_parts.push(format!(
                            "Supabase / {} / {}",
                            self.config.bucket, folder.name
                        ));
                    }
                }

                let storage_location = location_parts.join(" & ");
                let full_path = path_parts.join("\n");

                let files: Vec<FileItem> = file_rows
                    .iter()
                    .map(|r| self.file_row_to_item(&folder.name, r))
                    .collect();
                let total_size: u64 = files.iter().map(|f| f.size_bytes).sum();
                let activity = self.fetch_activity(token, "folder", &folder.id);

                Ok(ItemMetadata {
                    name: folder.name.clone(),
                    item_type: "folder".into(),
                    relative_path: folder.name.clone(),
                    full_path,
                    storage_location,
                    parent_folder: String::new(),
                    extension: String::new(),
                    size_bytes: total_size,
                    size_human: format_size(total_size),
                    created_by: folder.created_by,
                    created_at: fmt_iso_ts(&folder.created_at),
                    uploaded_by: folder.uploaded_by.unwrap_or_else(|| "—".into()),
                    uploaded_at: fmt_opt_ts(&folder.uploaded_at),
                    modified_by: folder.modified_by,
                    modified_at: fmt_iso_ts(&folder.modified_at),
                    last_downloaded_by: folder.last_downloaded_by.unwrap_or_else(|| "—".into()),
                    last_downloaded_at: fmt_opt_ts(&folder.last_downloaded_at),
                    download_count: folder.download_count.max(0) as u64,
                    sha256: None,
                    activity,
                    file_count: files.len(),
                    files,
                })
            }
            Some(file) => {
                let size = file.size_bytes.max(0) as u64;
                let rel_path = format!("{}/{}", folder.name, file.relative_in_folder);
                let (storage_location, full_path) = match parse_storage_key(&file.storage_key) {
                    StorageTarget::GDrive { account_id, .. } => {
                        let info = self.find_cached_account(token, &account_id);
                        (
                            self.format_gdrive_label(&info),
                            self.format_gdrive_path(&info, &rel_path),
                        )
                    }
                    StorageTarget::Supabase { .. } => (
                        format!("Supabase Storage ({})", self.config.bucket),
                        format!("Supabase / {} / {}", self.config.bucket, rel_path),
                    ),
                };
                let item = self.file_row_to_item(&folder.name, &file);
                let activity = self.fetch_activity(token, "file", &file.id);

                Ok(ItemMetadata {
                    name: file.name.clone(),
                    item_type: "file".into(),
                    relative_path: rel_path,
                    full_path,
                    storage_location,
                    parent_folder: folder.name,
                    extension: file.extension,
                    size_bytes: size,
                    size_human: format_size(size),
                    created_by: file.created_by,
                    created_at: fmt_iso_ts(&file.created_at),
                    uploaded_by: file.uploaded_by.unwrap_or_else(|| "—".into()),
                    uploaded_at: fmt_opt_ts(&file.uploaded_at),
                    modified_by: file.modified_by,
                    modified_at: fmt_iso_ts(&file.modified_at),
                    last_downloaded_by: file.last_downloaded_by.unwrap_or_else(|| "—".into()),
                    last_downloaded_at: fmt_opt_ts(&file.last_downloaded_at),
                    download_count: file.download_count.max(0) as u64,
                    sha256: if file.sha256.is_empty() {
                        None
                    } else {
                        Some(file.sha256)
                    },
                    activity,
                    file_count: 1,
                    files: vec![item],
                })
            }
        }
    }

    // ---------- Search & Recent Searches ----------
    pub fn suggest_items(
        &self,
        token: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchSuggestion>, String> {
        let norm_query = normalize_text(query);
        if norm_query.is_empty() {
            return Ok(Vec::new());
        }

        let min_threshold = if norm_query.chars().count() <= 2 {
            75.0
        } else {
            52.0
        };

        let folders = self.fetch_all_folders(token)?;
        let files = self.fetch_all_files(token)?;

        let folder_names: HashMap<String, String> = folders
            .iter()
            .map(|f| (f.id.clone(), f.name.clone()))
            .collect();
        let mut folder_stats: HashMap<String, (usize, u64)> = HashMap::new();
        for f in &files {
            let e = folder_stats.entry(f.folder_id.clone()).or_insert((0, 0));
            e.0 += 1;
            e.1 += f.size_bytes.max(0) as u64;
        }

        let mut results = Vec::new();
        for folder in &folders {
            let score = score_candidate(&norm_query, &folder.name, false);
            if score >= min_threshold {
                let (file_count, size_bytes) =
                    folder_stats.get(&folder.id).copied().unwrap_or((0, 0));
                results.push(SearchSuggestion {
                    name: folder.name.clone(),
                    item_type: "folder".into(),
                    relative_path: folder.name.clone(),
                    parent_folder: String::new(),
                    extension: String::new(),
                    size_bytes,
                    file_count,
                    score,
                });
            }
        }

        for file in &files {
            let score = score_candidate(&norm_query, &file.name, true);
            if score >= min_threshold {
                let parent_name = folder_names
                    .get(&file.folder_id)
                    .cloned()
                    .unwrap_or_default();
                let rel = if parent_name.is_empty() {
                    file.relative_in_folder.clone()
                } else {
                    format!("{parent_name}/{}", file.relative_in_folder)
                };
                results.push(SearchSuggestion {
                    name: file.name.clone(),
                    item_type: "file".into(),
                    relative_path: rel,
                    parent_folder: parent_name,
                    extension: file.extension.clone(),
                    size_bytes: file.size_bytes.max(0) as u64,
                    file_count: 1,
                    score,
                });
            }
        }

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    let a_rank = if a.item_type == "folder" { 0 } else { 1 };
                    let b_rank = if b.item_type == "folder" { 0 } else { 1 };
                    a_rank.cmp(&b_rank)
                })
                .then_with(|| a.name.len().cmp(&b.name.len()))
        });
        results.truncate(limit);
        Ok(results)
    }

    pub fn get_recent_searches(
        &self,
        token: &str,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<RecentSearchEntry>, String> {
        let rows: Vec<SbRecentRow> = self.rest_get(
            token,
            "recent_searches",
            &[
                ("user_id", format!("eq.{user_id}")),
                ("select", "query,item_type,relative_path,searched_at".into()),
                ("order", "searched_at.desc".into()),
                ("limit", limit.to_string()),
            ],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| RecentSearchEntry {
                query: r.query,
                item_type: r.item_type,
                relative_path: r.relative_path,
                timestamp: r.searched_at,
            })
            .collect())
    }

    pub fn record_recent_search(
        &self,
        token: &str,
        user_id: &str,
        query: &str,
        item_type: Option<String>,
        relative_path: Option<String>,
    ) -> Result<Vec<RecentSearchEntry>, String> {
        let trimmed = query.trim();
        let norm = normalize_text(trimmed);
        if !norm.is_empty() {
            let _ = self.rest_delete(
                token,
                "recent_searches",
                &[
                    ("user_id", format!("eq.{user_id}")),
                    ("normalized_query", format!("eq.{norm}")),
                ],
            );
            self.rest_post_unit(
                token,
                "recent_searches",
                &json!({
                    "user_id": user_id,
                    "query": trimmed,
                    "normalized_query": norm,
                    "item_type": item_type,
                    "relative_path": relative_path,
                    "searched_at": Utc::now().to_rfc3339()
                }),
                None,
            )?;
        }
        self.get_recent_searches(token, user_id, 10)
    }

    pub fn remove_recent_search(
        &self,
        token: &str,
        user_id: &str,
        query: &str,
    ) -> Result<Vec<RecentSearchEntry>, String> {
        let norm = normalize_text(query);
        self.rest_delete(
            token,
            "recent_searches",
            &[
                ("user_id", format!("eq.{user_id}")),
                ("normalized_query", format!("eq.{norm}")),
            ],
        )?;
        self.get_recent_searches(token, user_id, 10)
    }

    pub fn clear_recent_searches(&self, token: &str, user_id: &str) -> Result<(), String> {
        self.rest_delete(token, "recent_searches", &[("user_id", format!("eq.{user_id}"))])
    }

    // ---------- Folder Upload Inspection & Apply ----------
    pub fn inspect_folder_upload(
        &self,
        token: &str,
        source_folder: &Path,
        progress: &ProgressTracker,
    ) -> Result<FolderUploadInspection, String> {
        if !source_folder.exists() || !source_folder.is_dir() {
            return Err("Selected source is not a valid folder.".into());
        }
        let folder_name = source_folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Cannot determine folder name.".to_string())?;

        // Fast metadata-only walk (does NOT hash 1.8 GB before checking if folder exists!)
        let mut local_entries: BTreeMap<String, (String, u64, PathBuf)> = BTreeMap::new();
        for entry in WalkDir::new(source_folder)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if entry.file_type().is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(source_folder)
                    .map_err(|e| format!("Path error: {e}"))?;
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                local_entries.insert(rel_str.to_lowercase(), (rel_str, sz, entry.path().to_path_buf()));
            }
        }

        let existing_opt = self.find_folder_by_name(token, &folder_name)?;

        let total_source_files = local_entries.len();
        crate::logger::log(
            "UPLOAD",
            &format!(
                "inspect_folder_upload: folder='{}' local_files={} existing={}",
                folder_name,
                total_source_files,
                existing_opt.is_some()
            ),
        );

        let existing = match existing_opt {
            None => {
                let new_files = local_entries
                    .values()
                    .map(|(rel, sz, _)| DiffFileEntry {
                        relative_path: rel.clone(),
                        size_bytes: *sz,
                        size_human: format_size(*sz),
                        existing_size_bytes: None,
                        existing_size_human: None,
                    })
                    .collect();
                return Ok(FolderUploadInspection {
                    status: "ready".into(),
                    source_path: source_folder.to_string_lossy().to_string(),
                    folder_name,
                    existing_folder_name: None,
                    message: "Folder does not exist yet and is ready to upload to Supabase.".into(),
                    total_source_files: local_entries.len(),
                    new_files,
                    modified_files: Vec::new(),
                    existing_only_files: Vec::new(),
                    identical_files: Vec::new(),
                });
            }
            Some(f) => f,
        };

        let remote_files = self.fetch_folder_files_rows(token, &existing.id)?;
        let mut dst_snap: BTreeMap<String, (String, u64, String)> = BTreeMap::new();
        for rf in remote_files {
            dst_snap.insert(
                rf.relative_in_folder.to_lowercase(),
                (rf.relative_in_folder, rf.size_bytes.max(0) as u64, rf.sha256),
            );
        }

        let mut new_files = Vec::new();
        let mut modified_files = Vec::new();
        let mut identical_files = Vec::new();
        let mut existing_only_files = Vec::new();

        // Only hash files whose path AND byte size match an existing remote file
        let need_hash_count = local_entries
            .iter()
            .filter(|(k, (_, sz, _))| {
                dst_snap
                    .get(*k)
                    .map(|(_, ex_sz, ex_hash)| ex_sz == sz && !ex_hash.is_empty())
                    .unwrap_or(false)
            })
            .count();
        let mut hashed_idx = 0usize;

        for (key, (rel, sz, full_path)) in &local_entries {
            if progress.is_cancelled() {
                return Err(CANCELLED_ERR.to_string());
            }
            match dst_snap.get(key) {
                None => new_files.push(DiffFileEntry {
                    relative_path: rel.clone(),
                    size_bytes: *sz,
                    size_human: format_size(*sz),
                    existing_size_bytes: None,
                    existing_size_human: None,
                }),
                Some((_, ex_sz, _)) if ex_sz != sz => modified_files.push(DiffFileEntry {
                    relative_path: rel.clone(),
                    size_bytes: *sz,
                    size_human: format_size(*sz),
                    existing_size_bytes: Some(*ex_sz),
                    existing_size_human: Some(format_size(*ex_sz)),
                }),
                Some((_, ex_sz, ex_hash)) if ex_hash.is_empty() => {
                    // Remote has no checksum (e.g. synced from Google Drive) and size matches
                    identical_files.push(DiffFileEntry {
                        relative_path: rel.clone(),
                        size_bytes: *sz,
                        size_human: format_size(*sz),
                        existing_size_bytes: Some(*ex_sz),
                        existing_size_human: Some(format_size(*ex_sz)),
                    });
                }
                Some((_, ex_sz, ex_hash)) => {
                    hashed_idx += 1;
                    progress.step(hashed_idx, need_hash_count.max(1), format!("Comparing {rel}"));
                    let (_, hash) = hash_file(full_path)?;
                    if &hash == ex_hash {
                        identical_files.push(DiffFileEntry {
                            relative_path: rel.clone(),
                            size_bytes: *sz,
                            size_human: format_size(*sz),
                            existing_size_bytes: Some(*ex_sz),
                            existing_size_human: Some(format_size(*ex_sz)),
                        });
                    } else {
                        modified_files.push(DiffFileEntry {
                            relative_path: rel.clone(),
                            size_bytes: *sz,
                            size_human: format_size(*sz),
                            existing_size_bytes: Some(*ex_sz),
                            existing_size_human: Some(format_size(*ex_sz)),
                        });
                    }
                }
            }
        }

        for (key, (rel, sz, _)) in &dst_snap {
            if !local_entries.contains_key(key) {
                existing_only_files.push(DiffFileEntry {
                    relative_path: rel.clone(),
                    size_bytes: *sz,
                    size_human: format_size(*sz),
                    existing_size_bytes: Some(*sz),
                    existing_size_human: Some(format_size(*sz)),
                });
            }
        }

        if new_files.is_empty() && modified_files.is_empty() && existing_only_files.is_empty() {
            let plural = if local_entries.len() == 1 { "file" } else { "files" };
            return Ok(FolderUploadInspection {
                status: "exact_duplicate".into(),
                source_path: source_folder.to_string_lossy().to_string(),
                folder_name,
                existing_folder_name: Some(existing.name.clone()),
                message: format!(
                    "Folder '{}' with these exact {} ({}) already exists in Supabase.",
                    existing.name,
                    plural,
                    local_entries.len()
                ),
                total_source_files: local_entries.len(),
                new_files,
                modified_files,
                existing_only_files,
                identical_files,
            });
        }

        Ok(FolderUploadInspection {
            status: "conflict_different_files".into(),
            source_path: source_folder.to_string_lossy().to_string(),
            folder_name,
            existing_folder_name: Some(existing.name.clone()),
            message: format!(
                "Folder '{}' already exists in Supabase, but its files are different. Choose whether to replace the existing folder or add the new files into it.",
                existing.name
            ),
            total_source_files: local_entries.len(),
            new_files,
            modified_files,
            existing_only_files,
            identical_files,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_file_blob_only(
        &self,
        token: &str,
        folder_id: &str,
        folder_name: &str,
        local_file: &Path,
        rel_in_folder: &str,
        pool: &mut UploadPool,
        progress: &ProgressTracker,
        file_idx: usize,
        total_files: usize,
    ) -> Result<(String, String, String, u64, String, String, PoolTarget), String> {
        let file_name = local_file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Invalid file name.".to_string())?
            .to_string();
        let ext = local_file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_default();
        let (size_bytes, file_hash) = hash_file(local_file)?;
        let file_id = Uuid::new_v4().to_string();

        let rel_parent = Path::new(rel_in_folder)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("")
            .replace('\\', "/");
        let gdrive_folder_path = if rel_parent.is_empty() {
            folder_name.to_string()
        } else {
            format!("{folder_name}/{rel_parent}")
        };

        let targets = pool.ordered_targets(size_bytes);
        if targets.is_empty() {
            return Err(format!(
                "Not enough free space on any storage to upload '{}' ({}).",
                file_name,
                format_size(size_bytes)
            ));
        }

        let mut last_err = String::new();
        let mut uploaded_key: Option<(String, PoolTarget)> = None;

        for target in targets {
            let target_label = match &target {
                PoolTarget::GDrive { label, .. } => label.clone(),
                PoolTarget::Supabase => format!("Supabase Storage ({})", self.config.bucket),
            };

            let mut attempt = 0usize;
            loop {
                attempt += 1;
                if attempt == 1 {
                    progress.step(
                        file_idx,
                        total_files,
                        format!("{} -> {}", file_name, target_label),
                    );
                } else {
                    progress.step(
                        file_idx,
                        total_files,
                        format!(
                            "Retry {}/{} for '{}' on {}...",
                            attempt - 1,
                            UPLOAD_MAX_RETRIES,
                            file_name,
                            target_label
                        ),
                    );
                }

                let live_tok = self.fresh_token(token);
                let attempt_res: Result<String, UploadAttemptError> = match &target {
                    PoolTarget::GDrive { account_id, .. } => self.gdrive_upload_file_attempt(
                        &live_tok,
                        account_id,
                        local_file,
                        &file_name,
                        &gdrive_folder_path,
                        size_bytes,
                        &target_label,
                        progress,
                        file_idx,
                        total_files,
                    ),
                    PoolTarget::Supabase => {
                        let key = make_storage_key(folder_id, &file_id, &ext);
                        self.supabase_upload_file_attempt(
                            &live_tok,
                            &key,
                            local_file,
                            &file_name,
                            size_bytes,
                            progress,
                        )
                        .map(|()| key)
                    }
                };

                match attempt_res {
                    Ok(storage_key) => {
                        uploaded_key = Some((storage_key, target.clone()));
                        break;
                    }
                    Err(UploadAttemptError::QuotaFull(e)) => {
                        last_err = format!("{target_label}: {e}");
                        pool.mark_unavailable(&target);
                        progress.step(
                            file_idx,
                            total_files,
                            format!("{} is full, trying next storage...", target_label),
                        );
                        break;
                    }
                    Err(UploadAttemptError::FileTooLarge(e)) => {
                        last_err = format!("{target_label}: {e}");
                        progress.step(
                            file_idx,
                            total_files,
                            format!("{} rejected '{}', trying next storage...", target_label, file_name),
                        );
                        break;
                    }
                    Err(UploadAttemptError::Permanent(e)) => {
                        last_err = format!("{target_label}: {e}");
                        pool.mark_unavailable(&target);
                        progress.step(
                            file_idx,
                            total_files,
                            format!("{} unavailable, trying next storage...", target_label),
                        );
                        break;
                    }
                    Err(UploadAttemptError::Cancelled) => {
                        return Err(CANCELLED_ERR.to_string());
                    }
                    Err(UploadAttemptError::Transient(e)) => {
                        last_err = format!("{target_label}: {e}");
                        if attempt <= UPLOAD_MAX_RETRIES {
                            let delay_secs = (1u64 << (attempt - 1)).min(30); // 1s, 2s, 4s, 8s, 16s
                            progress.step(
                                file_idx,
                                total_files,
                                format!(
                                    "Error on {} (retry {}/{} in {}s)...",
                                    target_label, attempt, UPLOAD_MAX_RETRIES, delay_secs
                                ),
                            );
                            if progress.sleep_cancelable(delay_secs) {
                                return Err(CANCELLED_ERR.to_string());
                            }
                        } else {
                            progress.step(
                                file_idx,
                                total_files,
                                format!(
                                    "{} failed after {} retries, trying next storage...",
                                    target_label, UPLOAD_MAX_RETRIES
                                ),
                            );
                            break;
                        }
                    }
                }
            }

            if uploaded_key.is_some() {
                break;
            }
        }

        let (storage_key, chosen_target) = uploaded_key.ok_or_else(|| {
            format!(
                "Upload failed for '{}' on all storages (connection error or storage unavailable — please try again later). Last error: {}",
                file_name, last_err
            )
        })?;

        Ok((
            file_id,
            file_name,
            ext,
            size_bytes,
            file_hash,
            storage_key,
            chosen_target,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_file_with_pipeline(
        &self,
        token: &str,
        folder_id: &str,
        folder_name: &str,
        local_file: &Path,
        rel_in_folder: &str,
        actor: &str,
        action_label: &str,
        pool: &mut UploadPool,
        progress: &ProgressTracker,
        file_idx: usize,
        total_files: usize,
    ) -> Result<(String, PoolTarget), String> {
        let now = Utc::now().to_rfc3339();
        let (file_id, file_name, ext, size_bytes, file_hash, storage_key, chosen_target) = self
            .upload_file_blob_only(
                token,
                folder_id,
                folder_name,
                local_file,
                rel_in_folder,
                pool,
                progress,
                file_idx,
                total_files,
            )?;

        let live_tok = self.fresh_token(token);
        let ins = self.rest_post_unit(
            &live_tok,
            "files",
            &json!({
                "id": file_id,
                "folder_id": folder_id,
                "name": file_name,
                "relative_in_folder": rel_in_folder,
                "normalized_name": normalize_text(&file_name),
                "storage_key": storage_key,
                "extension": ext,
                "size_bytes": size_bytes as i64,
                "sha256": file_hash,
                "created_by": actor,
                "created_at": now,
                "uploaded_by": actor,
                "uploaded_at": now,
                "modified_by": actor,
                "modified_at": now
            }),
            None,
        );
        if let Err(e) = ins {
            self.storage_delete_keys(&live_tok, &[storage_key]);
            return Err(e);
        }

        pool.record_success(&chosen_target, size_bytes);
        self.log_activity(
            &live_tok,
            "file",
            &file_id,
            action_label,
            actor,
            &format!("In folder '{}'", folder_name),
        );
        Ok((format!("{folder_name}/{rel_in_folder}"), chosen_target))
    }

    pub fn apply_folder_upload(
        &self,
        token: &str,
        source_folder: &Path,
        mode: &str,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<FolderUploadResult, String> {
        self.apply_folder_upload_with_queue(token, source_folder, mode, actor, progress, None)
    }

    pub fn apply_folder_upload_with_queue(
        &self,
        token: &str,
        source_folder: &Path,
        mode: &str,
        actor: &str,
        progress: &ProgressTracker,
        queue_ctx: Option<(&crate::upload_queue::UploadQueueManager, &str)>,
    ) -> Result<FolderUploadResult, String> {
        if !source_folder.exists() || !source_folder.is_dir() {
            return Err("Selected source is not a valid folder.".into());
        }
        let folder_name = source_folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Cannot determine folder name.".to_string())?;
        let now = Utc::now().to_rfc3339();

        let source_files: Vec<(PathBuf, String)> = WalkDir::new(source_folder)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| {
                let rel = e
                    .path()
                    .strip_prefix(source_folder)
                    .ok()?
                    .to_string_lossy()
                    .replace('\\', "/");
                Some((e.path().to_path_buf(), rel))
            })
            .collect();

        let title = match mode {
            "replace" => format!("Replacing folder '{}'", folder_name),
            "merge" => format!("Merging folder '{}'", folder_name),
            "add_new" => format!("Adding new files to '{}'", folder_name),
            _ => format!("Uploading folder '{}'", folder_name),
        };
        let _guard = ProgressGuard::start(progress, "upload", title, source_files.len());

        let existing_opt = self.find_folder_by_name(token, &folder_name)?;

        match mode {
            "create" => {
                if existing_opt.is_some() {
                    return Err(format!("Folder '{}' already exists.", folder_name));
                }
                progress.step(0, source_files.len(), "Checking storage capacities...");
                let mut pool = self.prefetch_upload_pool(token, None);

                let mut rows: Vec<SbFolderRow> = self.rest_post(
                    token,
                    "folders",
                    &json!({
                        "name": folder_name,
                        "normalized_name": normalize_text(&folder_name),
                        "created_by": actor,
                        "created_at": now,
                        "uploaded_by": actor,
                        "uploaded_at": now,
                        "modified_by": actor,
                        "modified_at": now
                    }),
                    "return=representation",
                )?;
                let folder = rows
                    .pop()
                    .ok_or_else(|| "Failed to create folder.".to_string())?;

                if source_files.is_empty() && self.config.storage_provider == "gdrive" {
                    if let Some(drive_id) = pool.first_available_drive_id() {
                        let _ = self.gdrive_ensure_folder(token, &drive_id, &folder.name);
                    }
                }

                let total = source_files.len();
                let mut copied_paths = Vec::new();
                let mut failed_files = Vec::new();

                let mut set_storage_account = false;
                let mut cancelled = false;
                for (idx, (local_path, rel)) in source_files.iter().enumerate() {
                    if progress.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    match self.upload_file_with_pipeline(
                        token,
                        &folder.id,
                        &folder.name,
                        local_path,
                        rel,
                        actor,
                        "Uploaded file",
                        &mut pool,
                        progress,
                        idx,
                        total,
                    ) {
                        Ok((full_rel, chosen_target)) => {
                            if !set_storage_account {
                                set_storage_account = true;
                                let sa_id = match &chosen_target {
                                    PoolTarget::GDrive { account_id, .. } => {
                                        format!("gdrive:{account_id}")
                                    }
                                    PoolTarget::Supabase => "supabase".to_string(),
                                };
                                let live_tok = self.fresh_token(token);
                                let _ = self.rest_patch(
                                    &live_tok,
                                    "folders",
                                    &[("id", format!("eq.{}", folder.id))],
                                    &json!({ "storage_account_id": sa_id }),
                                );
                            }
                            if let Some((qm, job_id)) = queue_ctx {
                                qm.mark_completed(job_id, rel);
                            }
                            copied_paths.push(full_rel);
                            progress.step(idx + 1, total, rel);
                        }
                        Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                            cancelled = true;
                            break;
                        }
                        Err(err) => {
                            crate::logger::log(
                                "UPLOAD",
                                &format!("apply_folder_upload[create] FAIL [{}/{}] '{rel}': {err}", idx + 1, total),
                            );
                            failed_files.push(format!("{rel} ({err})"));
                            progress.step(idx + 1, total, format!("Failed: {rel}"));
                        }
                    }
                }

                if cancelled {
                    progress.set_rollback_status(format!(
                        "Cancelling & removing uploaded folder '{}'...",
                        folder.name
                    ));
                    crate::logger::log(
                        "CANCEL",
                        &format!(
                            "Rolling back folder upload '{}' ({} file(s) uploaded so far)",
                            folder.name,
                            copied_paths.len()
                        ),
                    );
                    let live_tok = self.fresh_token(token);
                    if let Ok(rows) = self.fetch_folder_files_rows(&live_tok, &folder.id) {
                        let keys: Vec<String> = rows
                            .iter()
                            .filter(|r| !is_folder_marker(r))
                            .map(|r| r.storage_key.clone())
                            .collect();
                        self.storage_delete_keys_with_progress(
                            &live_tok,
                            &keys,
                            progress,
                            &format!("Rolling back '{}'", folder.name),
                        );
                        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
                        for chunk in ids.chunks(50) {
                            let in_list = format!("in.({})", chunk.join(","));
                            let _ = self.rest_delete(
                                &live_tok,
                                "activity_log",
                                &[
                                    ("target_type", "eq.file".into()),
                                    ("target_id", in_list),
                                ],
                            );
                        }
                    }
                    if self.config.storage_provider == "gdrive" {
                        self.gdrive_delete_folder(&live_tok, "*", &folder.name, false);
                    }
                    let _ = self.rest_delete(
                        &live_tok,
                        "activity_log",
                        &[
                            ("target_type", "eq.folder".into()),
                            ("target_id", format!("eq.{}", folder.id)),
                        ],
                    );
                    let _ = self.rest_delete(
                        &live_tok,
                        "folders",
                        &[("id", format!("eq.{}", folder.id))],
                    );
                    return Err(CANCELLED_ERR.to_string());
                }

                let copied = copied_paths.len();
                let live_tok = self.fresh_token(token);
                self.log_activity(
                    &live_tok,
                    "folder",
                    &folder.id,
                    "Uploaded folder",
                    actor,
                    &format!("Uploaded {} file(s)", copied),
                );

                if copied == 0 && !failed_files.is_empty() {
                    let preview = if failed_files.len() > 5 {
                        format!(
                            "{}; ... and {} more",
                            failed_files[..5].join("; "),
                            failed_files.len() - 5
                        )
                    } else {
                        failed_files.join("; ")
                    };
                    return Err(format!(
                        "Could not upload files in '{}': {}",
                        folder.name, preview
                    ));
                }

                let message = if failed_files.is_empty() {
                    format!("Uploaded folder '{}' ({} file(s)).", folder.name, copied)
                } else {
                    let preview = if failed_files.len() > 5 {
                        format!(
                            "{}; ... and {} more",
                            failed_files[..5].join("; "),
                            failed_files.len() - 5
                        )
                    } else {
                        failed_files.join("; ")
                    };
                    format!(
                        "Uploaded {}/{} file(s) in '{}'. {} failed (try Add New Files later): {}",
                        copied,
                        total,
                        folder.name,
                        failed_files.len(),
                        preview
                    )
                };

                Ok(FolderUploadResult {
                    folder_name: folder.name.clone(),
                    mode: mode.into(),
                    copied_files: copied,
                    copied_relative_paths: copied_paths,
                    message,
                })
            }
            "replace" => {
                // Upload-First, Delete-Old-Last:
                // Old folder & old files remain 100% untouched until ALL new files upload successfully.
                // Cancelling at any point deletes only the newly uploaded blobs and leaves the old folder intact.
                let old_files = match existing_opt {
                    Some(ref ex) => self.fetch_folder_files_rows(token, &ex.id)?,
                    None => Vec::new(),
                };
                let (folder, created_new_folder) = match existing_opt {
                    Some(ex) => (ex, false),
                    None => {
                        let mut rows: Vec<SbFolderRow> = self.rest_post(
                            token,
                            "folders",
                            &json!({
                                "name": folder_name,
                                "normalized_name": normalize_text(&folder_name),
                                "created_by": actor,
                                "created_at": now,
                                "uploaded_by": actor,
                                "uploaded_at": now,
                                "modified_by": actor,
                                "modified_at": now
                            }),
                            "return=representation",
                        )?;
                        (
                            rows.pop()
                                .ok_or_else(|| "Failed to create folder.".to_string())?,
                            true,
                        )
                    }
                };

                progress.step(0, source_files.len(), "Checking storage capacities...");
                let mut pool = self.prefetch_upload_pool(token, None);

                let total = source_files.len();
                let mut staged_new: Vec<(String, String, String, String, u64, String, String)> =
                    Vec::new(); // (file_id, file_name, rel, ext, size_bytes, hash, storage_key)
                let mut copied_paths = Vec::new();
                let mut failed_files = Vec::new();
                let mut cancelled = false;

                for (idx, (local_path, rel)) in source_files.iter().enumerate() {
                    if progress.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    match self.upload_file_blob_only(
                        token,
                        &folder.id,
                        &folder.name,
                        local_path,
                        rel,
                        &mut pool,
                        progress,
                        idx,
                        total,
                    ) {
                        Ok((file_id, file_name, ext, size_bytes, file_hash, storage_key, target)) => {
                            pool.record_success(&target, size_bytes);
                            copied_paths.push(format!("{}/{rel}", folder.name));
                            staged_new.push((
                                file_id,
                                file_name,
                                rel.clone(),
                                ext,
                                size_bytes,
                                file_hash,
                                storage_key,
                            ));
                            progress.step(idx + 1, total, rel);
                        }
                        Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                            cancelled = true;
                            break;
                        }
                        Err(err) => {
                            crate::logger::log(
                                "UPLOAD",
                                &format!(
                                    "apply_folder_upload[replace] FAIL [{}/{}] '{rel}': {err}",
                                    idx + 1,
                                    total
                                ),
                            );
                            failed_files.push(format!("{rel} ({err})"));
                            progress.step(idx + 1, total, format!("Failed: {rel}"));
                        }
                    }
                }

                if cancelled || (staged_new.is_empty() && !failed_files.is_empty()) {
                    let live_tok = self.fresh_token(token);
                    let new_keys: Vec<String> =
                        staged_new.iter().map(|s| s.6.clone()).collect();
                    if !new_keys.is_empty() {
                        self.storage_delete_keys_with_progress(
                            &live_tok,
                            &new_keys,
                            progress,
                            "Rolling back new files (old folder preserved)",
                        );
                    }
                    if created_new_folder {
                        let _ = self.rest_delete(
                            &live_tok,
                            "folders",
                            &[("id", format!("eq.{}", folder.id))],
                        );
                    }
                    if cancelled {
                        return Err(CANCELLED_ERR.to_string());
                    }
                    return Err(format!(
                        "Could not replace '{}': {}",
                        folder.name,
                        failed_files.into_iter().take(5).collect::<Vec<_>>().join("; ")
                    ));
                }

                // Commit swap: remove old DB rows -> insert new DB rows -> delete old cloud blobs
                let live_tok = self.fresh_token(token);
                if !old_files.is_empty() {
                    progress.step(total, total, "Swapping old folder with new files...");
                    let old_ids: Vec<String> = old_files.iter().map(|f| f.id.clone()).collect();
                    for chunk in old_ids.chunks(50) {
                        let _ = self.rest_delete(
                            &live_tok,
                            "files",
                            &[("id", format!("in.({})", chunk.join(",")))],
                        );
                    }
                }

                for (file_id, file_name, rel, ext, size_bytes, file_hash, storage_key) in
                    &staged_new
                {
                    let _ = self.rest_post_unit(
                        &live_tok,
                        "files",
                        &json!({
                            "id": file_id,
                            "folder_id": folder.id,
                            "name": file_name,
                            "relative_in_folder": rel,
                            "normalized_name": normalize_text(file_name),
                            "storage_key": storage_key,
                            "extension": ext,
                            "size_bytes": *size_bytes as i64,
                            "sha256": file_hash,
                            "created_by": actor,
                            "created_at": now,
                            "uploaded_by": actor,
                            "uploaded_at": now,
                            "modified_by": actor,
                            "modified_at": now
                        }),
                        None,
                    );
                }

                if !old_files.is_empty() {
                    let old_keys: Vec<String> = old_files
                        .iter()
                        .filter(|f| !is_folder_marker(f))
                        .map(|f| f.storage_key.clone())
                        .collect();
                    self.storage_delete_keys_with_progress(
                        &live_tok,
                        &old_keys,
                        progress,
                        "Cleaning up old files",
                    );
                }

                let _ = self.rest_patch(
                    &live_tok,
                    "folders",
                    &[("id", format!("eq.{}", folder.id))],
                    &json!({
                        "uploaded_by": actor,
                        "uploaded_at": now,
                        "modified_by": actor,
                        "modified_at": now
                    }),
                );

                let copied = copied_paths.len();
                self.log_activity(
                    &live_tok,
                    "folder",
                    &folder.id,
                    "Replaced folder",
                    actor,
                    &format!("Replaced with {} file(s)", copied),
                );

                let message = if failed_files.is_empty() {
                    format!(
                        "Replaced folder '{}' with the uploaded folder ({} file(s)).",
                        folder.name, copied
                    )
                } else {
                    format!(
                        "Replaced folder '{}': uploaded {}/{} file(s), {} failed: {}",
                        folder.name,
                        copied,
                        total,
                        failed_files.len(),
                        failed_files.join("; ")
                    )
                };

                Ok(FolderUploadResult {
                    folder_name: folder.name.clone(),
                    mode: mode.into(),
                    copied_files: copied,
                    copied_relative_paths: copied_paths,
                    message,
                })
            }
            "add_new" => {
                let folder = existing_opt
                    .ok_or_else(|| format!("Folder '{}' not found.", folder_name))?;
                let existing_files = self.fetch_folder_files_rows(token, &folder.id)?;
                let was_empty = existing_files.is_empty();
                let affinity = Self::detect_folder_affinity(&existing_files);
                let existing_keys: std::collections::HashSet<String> = existing_files
                    .into_iter()
                    .map(|f| f.relative_in_folder.to_lowercase())
                    .collect();

                let to_add: Vec<(PathBuf, String)> = source_files
                    .into_iter()
                    .filter(|(_, rel)| !existing_keys.contains(&rel.to_lowercase()))
                    .collect();
                let total = to_add.len();

                progress.step(0, total, "Checking storage capacities...");
                let mut pool = self.prefetch_upload_pool(token, affinity);

                let mut copied_paths = Vec::new();
                let mut uploaded_rels = Vec::new();
                let mut failed_files = Vec::new();
                let mut cleaned_empty_ghost = false;
                let mut cancelled = false;

                for (idx, (local_path, rel)) in to_add.iter().enumerate() {
                    if progress.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    match self.upload_file_with_pipeline(
                        token,
                        &folder.id,
                        &folder.name,
                        local_path,
                        rel,
                        actor,
                        "Uploaded file",
                        &mut pool,
                        progress,
                        idx,
                        total,
                    ) {
                        Ok((full_rel, chosen_target)) => {
                            if was_empty && !cleaned_empty_ghost {
                                cleaned_empty_ghost = true;
                                let keep_id = match &chosen_target {
                                    PoolTarget::GDrive { account_id, .. } => {
                                        Some(account_id.as_str())
                                    }
                                    PoolTarget::Supabase => None,
                                };
                                self.cleanup_empty_folder_on_other_drives(
                                    token,
                                    &folder.name,
                                    keep_id,
                                );
                            }
                            uploaded_rels.push(rel.clone());
                            if let Some((qm, job_id)) = queue_ctx {
                                qm.mark_completed(job_id, rel);
                            }
                            copied_paths.push(full_rel);
                            progress.step(idx + 1, total, rel);
                        }
                        Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                            cancelled = true;
                            break;
                        }
                        Err(err) => {
                            crate::logger::log(
                                "UPLOAD",
                                &format!("apply_folder_upload[add_new] FAIL [{}/{}] '{rel}': {err}", idx + 1, total),
                            );
                            failed_files.push(format!("{rel} ({err})"));
                            progress.step(idx + 1, total, format!("Failed: {rel}"));
                        }
                    }
                }
                if cancelled {
                    let live_tok = self.fresh_token(token);
                    if !uploaded_rels.is_empty() {
                        if let Ok(rows) = self.fetch_folder_files_rows(&live_tok, &folder.id) {
                            let ul: Vec<String> = uploaded_rels.iter().map(|s| s.to_lowercase()).collect();
                            let to_rm: Vec<&SbFileRow> = rows
                                .iter()
                                .filter(|r| ul.contains(&r.relative_in_folder.replace('\\', "/").to_lowercase()))
                                .collect();
                            let keys: Vec<String> = to_rm
                                .iter()
                                .filter(|r| !is_folder_marker(r))
                                .map(|r| r.storage_key.clone())
                                .collect();
                            self.storage_delete_keys_with_progress(&live_tok, &keys, progress, "Rolling back added files");
                            let ids: Vec<String> = to_rm.iter().map(|r| r.id.clone()).collect();
                            for chunk in ids.chunks(50) {
                                let _ = self.rest_delete(&live_tok, "files", &[("id", format!("in.({})", chunk.join(",")))]);
                            }
                        }
                    }
                    return Err(CANCELLED_ERR.to_string());
                }

                let copied = copied_paths.len();
                if copied > 0 {
                    self.rest_patch(
                        token,
                        "folders",
                        &[("id", format!("eq.{}", folder.id))],
                        &json!({ "modified_by": actor, "modified_at": now }),
                    )?;
                    self.log_activity(
                        token,
                        "folder",
                        &folder.id,
                        "Added new files",
                        actor,
                        &format!("Added {} new file(s)", copied),
                    );
                }

                if copied == 0 && !failed_files.is_empty() {
                    return Err(format!(
                        "Failed to add files to '{}': {}",
                        folder.name,
                        failed_files.join("; ")
                    ));
                }

                let msg = if copied == 0 {
                    format!(
                        "No new files were added to '{}' (all uploaded file names already exist).",
                        folder.name
                    )
                } else if failed_files.is_empty() {
                    format!("Added {} new file(s) into folder '{}'.", copied, folder.name)
                } else {
                    format!(
                        "Added {}/{} new file(s) into '{}'. {} failed: {}",
                        copied,
                        total,
                        folder.name,
                        failed_files.len(),
                        failed_files.join("; ")
                    )
                };

                Ok(FolderUploadResult {
                    folder_name: folder.name,
                    mode: mode.into(),
                    copied_files: copied,
                    copied_relative_paths: copied_paths,
                    message: msg,
                })
            }
            "merge" => {
                // Merge:
                // - Missing in cloud -> upload
                // - Exists with same size & hash -> skip
                // - Exists with different size or hash -> upload-first, swap-last (safe on cancel)
                // - Extra cloud-only files (friend's files / subfolders) -> kept untouched
                let folder = existing_opt
                    .ok_or_else(|| format!("Folder '{}' not found.", folder_name))?;
                let existing_files = self.fetch_folder_files_rows(token, &folder.id)?;
                let affinity = Self::detect_folder_affinity(&existing_files);
                let mut existing_map: HashMap<String, SbFileRow> = HashMap::new();
                for f in existing_files {
                    if !is_folder_marker(&f) {
                        existing_map.insert(f.relative_in_folder.replace('\\', "/").to_lowercase(), f);
                    }
                }

                let total = source_files.len();
                progress.step(0, total, "Checking storage capacities...");
                let mut pool = self.prefetch_upload_pool(token, affinity);

                let mut copied_paths = Vec::new();
                let mut uploaded_new_keys: Vec<String> = Vec::new();
                let mut inserted_new_ids: Vec<String> = Vec::new();
                let mut failed_files = Vec::new();
                let mut skipped_count = 0usize;
                let mut updated_count = 0usize;
                let mut cancelled = false;

                for (idx, (local_path, rel)) in source_files.iter().enumerate() {
                    if progress.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    let key_lower = rel.replace('\\', "/").to_lowercase();
                    if let Some(ex_row) = existing_map.get(&key_lower) {
                        let local_size = fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
                        let same_size = ex_row.size_bytes.max(0) as u64 == local_size;
                        let is_same = if !same_size {
                            false
                        } else if ex_row.sha256.is_empty() {
                            true
                        } else {
                            hash_file(local_path)
                                .map(|(_, h)| h == ex_row.sha256)
                                .unwrap_or(false)
                        };
                        if is_same {
                            skipped_count += 1;
                            if let Some((qm, job_id)) = queue_ctx {
                                qm.mark_completed(job_id, rel);
                            }
                            progress.step(idx + 1, total, format!("Unchanged: {rel}"));
                            continue;
                        }

                        // Different size/hash -> Upload-First, Swap-Last
                        match self.upload_file_blob_only(
                            token,
                            &folder.id,
                            &folder.name,
                            local_path,
                            rel,
                            &mut pool,
                            progress,
                            idx,
                            total,
                        ) {
                            Ok((file_id, file_name, ext, size_bytes, file_hash, storage_key, target)) => {
                                let live_tok = self.fresh_token(token);
                                // Delete old DB row, insert new DB row, then remove old cloud blob
                                let _ = self.rest_delete(
                                    &live_tok,
                                    "files",
                                    &[("id", format!("eq.{}", ex_row.id))],
                                );
                                let ins = self.rest_post_unit(
                                    &live_tok,
                                    "files",
                                    &json!({
                                        "id": file_id,
                                        "folder_id": folder.id,
                                        "name": file_name,
                                        "relative_in_folder": rel,
                                        "normalized_name": normalize_text(&file_name),
                                        "storage_key": storage_key,
                                        "extension": ext,
                                        "size_bytes": size_bytes as i64,
                                        "sha256": file_hash,
                                        "created_by": actor,
                                        "created_at": now,
                                        "uploaded_by": actor,
                                        "uploaded_at": now,
                                        "modified_by": actor,
                                        "modified_at": now
                                    }),
                                    None,
                                );
                                if let Err(e) = ins {
                                    self.storage_delete_keys(&live_tok, &[storage_key]);
                                    failed_files.push(format!("{rel} ({e})"));
                                    continue;
                                }
                                if !is_folder_marker(ex_row) {
                                    self.storage_delete_keys(&live_tok, &[ex_row.storage_key.clone()]);
                                }
                                pool.record_success(&target, size_bytes);
                                updated_count += 1;
                                copied_paths.push(format!("{}/{rel}", folder.name));
                                if let Some((qm, job_id)) = queue_ctx {
                                    qm.mark_completed(job_id, rel);
                                }
                                progress.step(idx + 1, total, format!("Updated: {rel}"));
                            }
                            Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                                cancelled = true;
                                break;
                            }
                            Err(err) => {
                                failed_files.push(format!("{rel} ({err})"));
                                progress.step(idx + 1, total, format!("Failed: {rel}"));
                            }
                        }
                    } else {
                        // Missing in cloud -> upload new file
                        match self.upload_file_blob_only(
                            token,
                            &folder.id,
                            &folder.name,
                            local_path,
                            rel,
                            &mut pool,
                            progress,
                            idx,
                            total,
                        ) {
                            Ok((file_id, file_name, ext, size_bytes, file_hash, storage_key, target)) => {
                                let live_tok = self.fresh_token(token);
                                let ins = self.rest_post_unit(
                                    &live_tok,
                                    "files",
                                    &json!({
                                        "id": file_id,
                                        "folder_id": folder.id,
                                        "name": file_name,
                                        "relative_in_folder": rel,
                                        "normalized_name": normalize_text(&file_name),
                                        "storage_key": storage_key,
                                        "extension": ext,
                                        "size_bytes": size_bytes as i64,
                                        "sha256": file_hash,
                                        "created_by": actor,
                                        "created_at": now,
                                        "uploaded_by": actor,
                                        "uploaded_at": now,
                                        "modified_by": actor,
                                        "modified_at": now
                                    }),
                                    None,
                                );
                                if let Err(e) = ins {
                                    self.storage_delete_keys(&live_tok, &[storage_key]);
                                    failed_files.push(format!("{rel} ({e})"));
                                    continue;
                                }
                                pool.record_success(&target, size_bytes);
                                uploaded_new_keys.push(storage_key);
                                inserted_new_ids.push(file_id);
                                copied_paths.push(format!("{}/{rel}", folder.name));
                                if let Some((qm, job_id)) = queue_ctx {
                                    qm.mark_completed(job_id, rel);
                                }
                                progress.step(idx + 1, total, rel);
                            }
                            Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                                cancelled = true;
                                break;
                            }
                            Err(err) => {
                                failed_files.push(format!("{rel} ({err})"));
                                progress.step(idx + 1, total, format!("Failed: {rel}"));
                            }
                        }
                    }
                }

                if cancelled {
                    let live_tok = self.fresh_token(token);
                    if !uploaded_new_keys.is_empty() {
                        self.storage_delete_keys_with_progress(
                            &live_tok,
                            &uploaded_new_keys,
                            progress,
                            "Rolling back newly merged files",
                        );
                    }
                    for chunk in inserted_new_ids.chunks(50) {
                        let _ = self.rest_delete(
                            &live_tok,
                            "files",
                            &[("id", format!("in.({})", chunk.join(",")))],
                        );
                    }
                    return Err(CANCELLED_ERR.to_string());
                }

                let copied = copied_paths.len();
                if copied > 0 {
                    let live_tok = self.fresh_token(token);
                    let _ = self.rest_patch(
                        &live_tok,
                        "folders",
                        &[("id", format!("eq.{}", folder.id))],
                        &json!({ "modified_by": actor, "modified_at": now }),
                    );
                    self.log_activity(
                        &live_tok,
                        "folder",
                        &folder.id,
                        "Merged folder",
                        actor,
                        &format!(
                            "Merged {copied} file(s) ({updated_count} updated, {skipped_count} unchanged)"
                        ),
                    );
                }
                if copied == 0 && skipped_count == 0 && !failed_files.is_empty() {
                    return Err(format!(
                        "Failed to merge '{}': {}",
                        folder.name,
                        failed_files.into_iter().take(5).collect::<Vec<_>>().join("; ")
                    ));
                }
                let msg = if failed_files.is_empty() {
                    format!(
                        "Merged '{}': {} new, {} updated, {} unchanged (existing cloud-only files kept).",
                        folder.name,
                        copied.saturating_sub(updated_count),
                        updated_count,
                        skipped_count
                    )
                } else {
                    format!(
                        "Merged '{}' with warnings: {} uploaded/updated, {} failed.",
                        folder.name,
                        copied,
                        failed_files.len()
                    )
                };
                Ok(FolderUploadResult {
                    folder_name: folder.name,
                    mode: mode.into(),
                    copied_files: copied,
                    copied_relative_paths: copied_paths,
                    message: msg,
                })
            }
            _ => Err(format!("Unsupported upload mode: {}", mode)),
        }
    }

    pub fn resume_upload_job(
        &self,
        token: &str,
        job: &crate::upload_queue::PendingUploadJob,
        queue: &crate::upload_queue::UploadQueueManager,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<FolderUploadResult, String> {
        // Live-check EVERY file in job.files against the actual cloud state right now:
        // - Missing in cloud (never uploaded or deleted by a friend) -> upload / re-upload
        // - Exists with matching size & hash -> skip (no duplicates)
        // - Exists with different size or hash -> upload-first, swap-last (except add_new mode)
        // - Cloud-only extra files (friend's files / subfolders) -> kept untouched
        if job.files.is_empty() {
            queue.clear_for_user(&job.user_id);
            return Ok(FolderUploadResult {
                folder_name: job.target_folder.clone(),
                mode: "resume".into(),
                copied_files: 0,
                copied_relative_paths: Vec::new(),
                message: "No pending files left to upload.".into(),
            });
        }

        let (root_name, _) = split_folder_rel(&job.target_folder);
        let now = Utc::now().to_rfc3339();
        let folder = match self.find_folder_by_name(token, &root_name)? {
            Some(f) => f,
            None => {
                let mut rows: Vec<SbFolderRow> = self.rest_post(
                    token,
                    "folders",
                    &json!({
                        "name": root_name,
                        "normalized_name": normalize_text(&root_name),
                        "created_by": actor,
                        "created_at": now,
                        "uploaded_by": actor,
                        "uploaded_at": now,
                        "modified_by": actor,
                        "modified_at": now
                    }),
                    "return=representation",
                )?;
                rows.pop()
                    .ok_or_else(|| "Failed to recreate folder for resume.".to_string())?
            }
        };

        let existing_rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let affinity = Self::detect_folder_affinity(&existing_rows).or_else(|| {
            folder
                .storage_account_id
                .as_deref()
                .and_then(|s| s.strip_prefix("gdrive:"))
                .map(|s| s.to_string())
        });
        let mut existing_map: HashMap<String, SbFileRow> = HashMap::new();
        for r in existing_rows {
            if !is_folder_marker(&r) {
                existing_map.insert(r.relative_in_folder.replace('\\', "/").to_lowercase(), r);
            }
        }

        let update_on_diff = job.kind != "folder_add_new";
        let total = job.files.len();
        let _guard = ProgressGuard::start(
            progress,
            "upload",
            format!("Resuming & verifying '{}' ({total} file(s))...", job.target_folder),
            total,
        );
        progress.step(0, total, "Comparing local queue with live cloud state...");
        let mut pool = self.prefetch_upload_pool(token, affinity);

        let mut uploaded_new_keys = Vec::new();
        let mut inserted_new_ids = Vec::new();
        let mut uploaded_full_paths = Vec::new();
        let mut failed_files = Vec::new();
        let mut skipped_count = 0usize;
        let mut updated_count = 0usize;
        let mut cancelled = false;

        for (idx, entry) in job.files.iter().enumerate() {
            if progress.is_cancelled() {
                cancelled = true;
                break;
            }
            let local_path = Path::new(&entry.local_path);
            let rel_key = entry.rel_in_folder.replace('\\', "/").to_lowercase();

            if let Some(ex_row) = existing_map.get(&rel_key) {
                let local_size = if local_path.exists() {
                    fs::metadata(local_path).map(|m| m.len()).unwrap_or(entry.size_bytes)
                } else {
                    entry.size_bytes
                };
                let same_size = ex_row.size_bytes.max(0) as u64 == local_size;
                let is_same = if !same_size {
                    false
                } else if ex_row.sha256.is_empty() || !local_path.exists() {
                    true
                } else {
                    hash_file(local_path)
                        .map(|(_, h)| h == ex_row.sha256)
                        .unwrap_or(false)
                };

                if is_same || !update_on_diff {
                    skipped_count += 1;
                    queue.mark_completed(&job.id, &entry.rel_in_folder);
                    progress.step(idx + 1, total, format!("Verified in cloud: {}", entry.rel_in_folder));
                    continue;
                }

                // Exists with different size/hash -> upload-first, swap-last
                if !local_path.exists() {
                    failed_files.push(format!("{} (local file not found)", entry.rel_in_folder));
                    continue;
                }
                match self.upload_file_blob_only(
                    token,
                    &folder.id,
                    &folder.name,
                    local_path,
                    &entry.rel_in_folder,
                    &mut pool,
                    progress,
                    idx,
                    total,
                ) {
                    Ok((file_id, file_name, ext, size_bytes, file_hash, storage_key, target)) => {
                        let live_tok = self.fresh_token(token);
                        let _ = self.rest_delete(
                            &live_tok,
                            "files",
                            &[("id", format!("eq.{}", ex_row.id))],
                        );
                        let ins = self.rest_post_unit(
                            &live_tok,
                            "files",
                            &json!({
                                "id": file_id,
                                "folder_id": folder.id,
                                "name": file_name,
                                "relative_in_folder": entry.rel_in_folder,
                                "normalized_name": normalize_text(&file_name),
                                "storage_key": storage_key,
                                "extension": ext,
                                "size_bytes": size_bytes as i64,
                                "sha256": file_hash,
                                "created_by": actor,
                                "created_at": now,
                                "uploaded_by": actor,
                                "uploaded_at": now,
                                "modified_by": actor,
                                "modified_at": now
                            }),
                            None,
                        );
                        if let Err(e) = ins {
                            self.storage_delete_keys(&live_tok, &[storage_key]);
                            failed_files.push(format!("{} ({e})", entry.rel_in_folder));
                            continue;
                        }
                        self.storage_delete_keys(&live_tok, &[ex_row.storage_key.clone()]);
                        pool.record_success(&target, size_bytes);
                        queue.mark_completed(&job.id, &entry.rel_in_folder);
                        updated_count += 1;
                        uploaded_full_paths.push(format!("{}/{}", folder.name, entry.rel_in_folder));
                        progress.step(idx + 1, total, format!("Updated: {}", entry.rel_in_folder));
                    }
                    Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                        cancelled = true;
                        break;
                    }
                    Err(err) => {
                        failed_files.push(format!("{} ({err})", entry.rel_in_folder));
                        progress.step(idx + 1, total, format!("Failed: {}", entry.rel_in_folder));
                    }
                }
            } else {
                // Missing in cloud -> upload / re-upload it
                if !local_path.exists() {
                    failed_files.push(format!("{} (local file not found)", entry.rel_in_folder));
                    continue;
                }
                match self.upload_file_blob_only(
                    token,
                    &folder.id,
                    &folder.name,
                    local_path,
                    &entry.rel_in_folder,
                    &mut pool,
                    progress,
                    idx,
                    total,
                ) {
                    Ok((file_id, file_name, ext, size_bytes, file_hash, storage_key, target)) => {
                        let live_tok = self.fresh_token(token);
                        let ins = self.rest_post_unit(
                            &live_tok,
                            "files",
                            &json!({
                                "id": file_id,
                                "folder_id": folder.id,
                                "name": file_name,
                                "relative_in_folder": entry.rel_in_folder,
                                "normalized_name": normalize_text(&file_name),
                                "storage_key": storage_key,
                                "extension": ext,
                                "size_bytes": size_bytes as i64,
                                "sha256": file_hash,
                                "created_by": actor,
                                "created_at": now,
                                "uploaded_by": actor,
                                "uploaded_at": now,
                                "modified_by": actor,
                                "modified_at": now
                            }),
                            None,
                        );
                        if let Err(e) = ins {
                            self.storage_delete_keys(&live_tok, &[storage_key]);
                            failed_files.push(format!("{} ({e})", entry.rel_in_folder));
                            continue;
                        }
                        pool.record_success(&target, size_bytes);
                        queue.mark_completed(&job.id, &entry.rel_in_folder);
                        uploaded_new_keys.push(storage_key);
                        inserted_new_ids.push(file_id);
                        uploaded_full_paths.push(format!("{}/{}", folder.name, entry.rel_in_folder));
                        progress.step(idx + 1, total, &entry.rel_in_folder);
                    }
                    Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                        cancelled = true;
                        break;
                    }
                    Err(err) => {
                        failed_files.push(format!("{} ({err})", entry.rel_in_folder));
                        progress.step(idx + 1, total, format!("Failed: {}", entry.rel_in_folder));
                    }
                }
            }
        }

        if cancelled {
            progress.set_rollback_status("Cancelling & removing resumed uploads...");
            let live_tok = self.fresh_token(token);
            if !uploaded_new_keys.is_empty() {
                self.storage_delete_keys_with_progress(
                    &live_tok,
                    &uploaded_new_keys,
                    progress,
                    "Rolling back resumed files",
                );
            }
            for chunk in inserted_new_ids.chunks(50) {
                let _ = self.rest_delete(
                    &live_tok,
                    "files",
                    &[("id", format!("in.({})", chunk.join(",")))],
                );
            }
            return Err(CANCELLED_ERR.to_string());
        }

        queue.clear_for_user(&job.user_id);
        let copied = uploaded_full_paths.len();
        if copied == 0 && skipped_count == 0 && !failed_files.is_empty() {
            return Err(failed_files.into_iter().take(5).collect::<Vec<_>>().join("; "));
        }
        let message = if failed_files.is_empty() {
            format!(
                "Resumed '{}': {} uploaded ({} updated), {} already in cloud.",
                job.target_folder, copied, updated_count, skipped_count
            )
        } else {
            format!(
                "Resumed '{}': {} uploaded, {} already in cloud, {} failed.",
                job.target_folder,
                copied,
                skipped_count,
                failed_files.len()
            )
        };
        Ok(FolderUploadResult {
            folder_name: job.target_folder.clone(),
            mode: "resume".into(),
            copied_files: copied,
            copied_relative_paths: uploaded_full_paths,
            message,
        })
    }

    /// Upload a local folder (preserving its entire nested subfolder tree) INSIDE an existing folder path.
    #[allow(dead_code)]
    pub fn upload_folder_into_parent(
        &self,
        token: &str,
        parent_folder_path: &str,
        source_folder: &Path,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<FolderUploadResult, String> {
        self.upload_folder_into_parent_with_queue(
            token,
            parent_folder_path,
            source_folder,
            actor,
            progress,
            None,
        )
    }

    pub fn upload_folder_into_parent_with_queue(
        &self,
        token: &str,
        parent_folder_path: &str,
        source_folder: &Path,
        actor: &str,
        progress: &ProgressTracker,
        queue_ctx: Option<(&crate::upload_queue::UploadQueueManager, &str)>,
    ) -> Result<FolderUploadResult, String> {
        if !source_folder.exists() || !source_folder.is_dir() {
            return Err("Selected source is not a valid folder.".into());
        }
        let sub_name = source_folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Cannot determine folder name.".to_string())?;
        let (root_name, parent_sub) = split_folder_rel(parent_folder_path);
        let folder = self
            .find_folder_by_name(token, &root_name)?
            .ok_or_else(|| format!("Parent folder '{}' not found.", root_name))?;

        let target_prefix = if parent_sub.is_empty() {
            sub_name.clone()
        } else {
            format!("{parent_sub}/{sub_name}")
        };

        let source_files: Vec<(PathBuf, String)> = WalkDir::new(source_folder)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| {
                let rel = e
                    .path()
                    .strip_prefix(source_folder)
                    .ok()?
                    .to_string_lossy()
                    .replace('\\', "/");
                Some((e.path().to_path_buf(), format!("{target_prefix}/{rel}")))
            })
            .collect();

        let total = source_files.len();
        let _guard = ProgressGuard::start(
            progress,
            "upload",
            format!("Uploading folder '{}' into '{}'", sub_name, parent_folder_path),
            total,
        );

        let existing_rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let affinity = Self::detect_folder_affinity(&existing_rows).or_else(|| {
            folder
                .storage_account_id
                .as_deref()
                .and_then(|s| s.strip_prefix("gdrive:"))
                .map(|s| s.to_string())
        });
        let existing_set: Vec<String> = existing_rows
            .iter()
            .map(|r| r.relative_in_folder.replace('\\', "/").to_lowercase())
            .collect();

        progress.step(0, total, "Checking storage capacities...");
        let mut pool = self.prefetch_upload_pool(token, affinity);

        // If empty folder, create a folder marker so it appears in the UI
        let mut created_marker_id: Option<String> = None;
        if source_files.is_empty() {
            let marker_rel = format!("{target_prefix}/{FOLDER_MARKER_NAME}");
            if !existing_set.contains(&marker_rel.to_lowercase()) {
                let mid = Uuid::new_v4().to_string();
                let now = Utc::now().to_rfc3339();
                let _ = self.rest_post_unit(
                    token,
                    "files",
                    &json!({
                        "id": mid,
                        "folder_id": folder.id,
                        "name": FOLDER_MARKER_NAME,
                        "relative_in_folder": marker_rel,
                        "normalized_name": normalize_text(FOLDER_MARKER_NAME),
                        "storage_key": format!("marker:{mid}"),
                        "extension": "",
                        "size_bytes": 0,
                        "sha256": "",
                        "created_by": actor,
                        "created_at": now,
                        "uploaded_by": actor,
                        "uploaded_at": now,
                        "modified_by": actor,
                        "modified_at": now
                    }),
                    None,
                );
                created_marker_id = Some(mid);
            }
            if self.config.storage_provider == "gdrive" {
                if let Some(did) = pool.first_available_drive_id() {
                    let _ = self.gdrive_ensure_folder(token, &did, &format!("{}/{}", folder.name, target_prefix));
                }
            }
        }

        let mut uploaded_rels: Vec<String> = Vec::new();
        let mut uploaded_full_paths: Vec<String> = Vec::new();
        let mut failed_files: Vec<String> = Vec::new();
        let mut cancelled = false;

        for (idx, (local_path, rel_in_folder)) in source_files.iter().enumerate() {
            if progress.is_cancelled() {
                cancelled = true;
                break;
            }
            if existing_set.contains(&rel_in_folder.to_lowercase()) {
                progress.step(idx + 1, total, format!("Skipped existing: {rel_in_folder}"));
                continue;
            }
            match self.upload_file_with_pipeline(
                token,
                &folder.id,
                &folder.name,
                local_path,
                rel_in_folder,
                actor,
                "Uploaded file",
                &mut pool,
                progress,
                idx,
                total,
            ) {
                Ok((full_rel, _)) => {
                    if let Some((qm, job_id)) = queue_ctx {
                        qm.mark_completed(job_id, rel_in_folder);
                    }
                    uploaded_rels.push(rel_in_folder.clone());
                    uploaded_full_paths.push(full_rel);
                    progress.step(idx + 1, total, rel_in_folder);
                }
                Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                    cancelled = true;
                    break;
                }
                Err(err) => {
                    failed_files.push(format!("{rel_in_folder} ({err})"));
                    progress.step(idx + 1, total, format!("Failed: {rel_in_folder}"));
                }
            }
        }

        if cancelled {
            progress.set_rollback_status(format!(
                "Cancelling & removing uploaded files from '{}'...",
                sub_name
            ));
            let live_tok = self.fresh_token(token);
            if let Some(mid) = created_marker_id {
                let _ = self.rest_delete(&live_tok, "files", &[("id", format!("eq.{mid}"))]);
            }
            if !uploaded_rels.is_empty() {
                if let Ok(rows) = self.fetch_folder_files_rows(&live_tok, &folder.id) {
                    let uploaded_lower: Vec<String> =
                        uploaded_rels.iter().map(|s| s.to_lowercase()).collect();
                    let to_remove: Vec<&SbFileRow> = rows
                        .iter()
                        .filter(|r| {
                            uploaded_lower.contains(&r.relative_in_folder.replace('\\', "/").to_lowercase())
                        })
                        .collect();
                    let keys: Vec<String> = to_remove
                        .iter()
                        .filter(|r| !is_folder_marker(r))
                        .map(|r| r.storage_key.clone())
                        .collect();
                    self.storage_delete_keys_with_progress(&live_tok, &keys, progress, "Rolling back uploaded files");
                    let ids: Vec<String> = to_remove.iter().map(|r| r.id.clone()).collect();
                    for chunk in ids.chunks(50) {
                        let _ = self.rest_delete(&live_tok, "files", &[("id", format!("in.({})", chunk.join(",")))]);
                    }
                }
            }
            return Err(CANCELLED_ERR.to_string());
        }

        let copied = uploaded_full_paths.len();
        if copied == 0 && !failed_files.is_empty() {
            return Err(failed_files.into_iter().take(5).collect::<Vec<_>>().join("; "));
        }
        let message = if failed_files.is_empty() {
            format!("Uploaded folder '{}' ({} file(s)) into '{}'.", sub_name, copied, parent_folder_path)
        } else {
            format!(
                "Uploaded {}/{} file(s) of '{}' into '{}'. {} failed.",
                copied, total, sub_name, parent_folder_path, failed_files.len()
            )
        };
        Ok(FolderUploadResult {
            folder_name: format!("{}/{}", folder.name, target_prefix),
            mode: "create".into(),
            copied_files: copied,
            copied_relative_paths: uploaded_full_paths,
            message,
        })
    }

    pub fn upload_files_to_folder(
        &self,
        token: &str,
        folder_name: &str,
        source_files: &[PathBuf],
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<FileUploadResult, String> {
        self.upload_files_to_folder_with_queue(token, folder_name, source_files, actor, progress, None)
    }

    pub fn upload_files_to_folder_with_queue(
        &self,
        token: &str,
        folder_name: &str,
        source_files: &[PathBuf],
        actor: &str,
        progress: &ProgressTracker,
        queue_ctx: Option<(&crate::upload_queue::UploadQueueManager, &str)>,
    ) -> Result<FileUploadResult, String> {
        let trimmed = folder_name.trim();
        if trimmed.is_empty() {
            return Err("You must open a folder first before uploading files.".into());
        }
        let (root_name, sub_prefix) = split_folder_rel(trimmed);
        let valid_files: Vec<&PathBuf> = source_files
            .iter()
            .filter(|p| p.exists() && p.is_file())
            .collect();
        let total = valid_files.len();
        let _guard = ProgressGuard::start(
            progress,
            "upload",
            format!("Uploading {} file(s) to '{}'", total, trimmed),
            total,
        );

        let folder = self
            .find_folder_by_name(token, &root_name)?
            .ok_or_else(|| format!("Target folder '{}' does not exist.", root_name))?;

        let existing_rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let was_empty = existing_rows.iter().all(is_folder_marker);
        let affinity = Self::detect_folder_affinity(&existing_rows).or_else(|| {
            folder
                .storage_account_id
                .as_deref()
                .and_then(|s| s.strip_prefix("gdrive:"))
                .map(|s| s.to_string())
        });
        let mut existing_names: Vec<String> = existing_rows
            .into_iter()
            .map(|f| f.relative_in_folder.replace('\\', "/").to_lowercase())
            .collect();

        progress.step(0, total, "Checking storage capacities...");
        let mut pool = self.prefetch_upload_pool(token, affinity);

        let mut uploaded = Vec::new();
        let mut uploaded_rels = Vec::new();
        let mut already_exists = Vec::new();
        let mut failed_files = Vec::new();
        let mut cleaned_empty_ghost = false;
        let mut cancelled = false;

        for (idx, src) in valid_files.iter().enumerate() {
            if progress.is_cancelled() {
                cancelled = true;
                break;
            }
            let file_name = match src.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let rel_in_folder = if sub_prefix.is_empty() {
                file_name.clone()
            } else {
                format!("{sub_prefix}/{file_name}")
            };
            let lower = rel_in_folder.to_lowercase();
            if existing_names.contains(&lower) {
                already_exists.push(file_name);
                progress.step(idx + 1, total, "Skipped duplicate");
                continue;
            }

            match self.upload_file_with_pipeline(
                token,
                &folder.id,
                &folder.name,
                src,
                &rel_in_folder,
                actor,
                "Uploaded file",
                &mut pool,
                progress,
                idx,
                total,
            ) {
                Ok((_, chosen_target)) => {
                    if was_empty && !cleaned_empty_ghost {
                        cleaned_empty_ghost = true;
                        let (keep_id, new_sa_id) = match &chosen_target {
                            PoolTarget::GDrive { account_id, .. } => {
                                (Some(account_id.as_str()), format!("gdrive:{account_id}"))
                            }
                            PoolTarget::Supabase => (None, "supabase".to_string()),
                        };
                        self.cleanup_empty_folder_on_other_drives(token, &folder.name, keep_id);
                        let _ = self.rest_patch(
                            token,
                            "folders",
                            &[("id", format!("eq.{}", folder.id))],
                            &json!({ "storage_account_id": new_sa_id }),
                        );
                    }
                    if let Some((qm, job_id)) = queue_ctx {
                        qm.mark_completed(job_id, &rel_in_folder);
                    }
                    existing_names.push(lower);
                    uploaded.push(file_name.clone());
                    uploaded_rels.push(rel_in_folder);
                    progress.step(idx + 1, total, &file_name);
                }
                Err(err) if err == CANCELLED_ERR || progress.is_cancelled() => {
                    cancelled = true;
                    break;
                }
                Err(err) => {
                    failed_files.push(format!("{file_name} ({err})"));
                    progress.step(idx + 1, total, format!("Failed: {file_name}"));
                }
            }
        }

        if cancelled {
            progress.set_rollback_status("Cancelling & removing uploaded files...");
            if !uploaded_rels.is_empty() {
                let live_tok = self.fresh_token(token);
                if let Ok(rows) = self.fetch_folder_files_rows(&live_tok, &folder.id) {
                    let uploaded_lower: Vec<String> =
                        uploaded_rels.iter().map(|s| s.to_lowercase()).collect();
                    let to_remove: Vec<&SbFileRow> = rows
                        .iter()
                        .filter(|r| {
                            uploaded_lower
                                .contains(&r.relative_in_folder.replace('\\', "/").to_lowercase())
                        })
                        .collect();
                    let keys: Vec<String> = to_remove
                        .iter()
                        .filter(|r| !is_folder_marker(r))
                        .map(|r| r.storage_key.clone())
                        .collect();
                    self.storage_delete_keys_with_progress(&live_tok, &keys, progress, "Rolling back uploaded files");
                    let ids: Vec<String> = to_remove.iter().map(|r| r.id.clone()).collect();
                    for chunk in ids.chunks(50) {
                        let _ = self.rest_delete(&live_tok, "files", &[("id", format!("in.({})", chunk.join(",")))]);
                    }
                }
            }
            return Err(CANCELLED_ERR.to_string());
        }

        if !uploaded.is_empty() {
            let now = Utc::now().to_rfc3339();
            self.rest_patch(
                token,
                "folders",
                &[("id", format!("eq.{}", folder.id))],
                &json!({ "modified_by": actor, "modified_at": now }),
            )?;
            self.log_activity(
                token,
                "folder",
                &folder.id,
                "Uploaded files",
                actor,
                &format!("Added {} file(s): {}", uploaded.len(), uploaded.join(", ")),
            );
        }

        if uploaded.is_empty() && already_exists.is_empty() && !failed_files.is_empty() {
            return Err(failed_files.join("; "));
        }

        let mut message = match (uploaded.len(), already_exists.len()) {
            (0, 0) => "No files selected.".into(),
            (u, 0) => format!("Uploaded {} file(s) into '{}'.", u, folder.name),
            (0, 1) => format!(
                "The file '{}' already exists in folder '{}'.",
                already_exists[0], folder.name
            ),
            (0, e) => format!(
                "{} file(s) already exist in folder '{}': {}.",
                e,
                folder.name,
                already_exists.join(", ")
            ),
            (u, e) => format!(
                "Uploaded {} file(s) into '{}'. Skipped {} existing file(s): {}.",
                u,
                folder.name,
                e,
                already_exists.join(", ")
            ),
        };
        if !failed_files.is_empty() {
            message.push_str(&format!(
                " {} file(s) failed: {}",
                failed_files.len(),
                failed_files.join("; ")
            ));
        }

        Ok(FileUploadResult {
            folder_name: folder.name,
            uploaded,
            already_exists,
            message,
        })
    }

    /// Download full object and verify exact byte size + SHA-256.
    /// Automatically redoes the entire file download up to 2 times (3 total attempts) on mismatch or hiccup.
    fn download_and_verify_with_retry(
        &self,
        token: &str,
        storage_key: &str,
        expected_size: u64,
        expected_sha256: &str,
        file_name: &str,
        progress: &ProgressTracker,
    ) -> Result<Vec<u8>, String> {
        const MAX_FULL_RETRIES: usize = 2;
        let mut last_err = String::new();
        for attempt in 0..=MAX_FULL_RETRIES {
            if progress.is_cancelled() {
                return Err(CANCELLED_ERR.to_string());
            }
            if attempt > 0 {
                progress.step(
                    0,
                    0,
                    format!(
                        "Integrity retry {attempt}/{MAX_FULL_RETRIES} for '{file_name}'..."
                    ),
                );
                if progress.sleep_cancelable(1u64 << (attempt - 1)) {
                    return Err(CANCELLED_ERR.to_string());
                }
            }
            match self.storage_download_bytes(token, storage_key) {
                Ok(bytes) => {
                    match Self::verify_bytes_integrity(
                        &bytes,
                        expected_size,
                        expected_sha256,
                        file_name,
                    ) {
                        Ok(()) => return Ok(bytes),
                        Err(e) => last_err = e,
                    }
                }
                Err(e) => last_err = e,
            }
        }
        Err(format!(
            "{last_err} (failed after {} full attempts)",
            MAX_FULL_RETRIES + 1
        ))
    }

    // ---------- Download ----------
    pub fn download_file_to(
        &self,
        token: &str,
        relative_path: &str,
        destination_file: &Path,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<String, String> {
        let (_, file_opt) = self.resolve_target(token, relative_path)?;
        let file = file_opt.ok_or_else(|| "Target is not a file.".to_string())?;
        let _guard = ProgressGuard::start(
            progress,
            "download",
            format!("Downloading '{}'", file.name),
            0,
        );
        progress.step(0, 0, &file.name);

        let bytes = self.download_and_verify_with_retry(
            token,
            &file.storage_key,
            file.size_bytes.max(0) as u64,
            &file.sha256,
            &file.name,
            progress,
        )?;
        if let Some(parent) = destination_file.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create destination dir: {e}"))?;
        }
        // Atomic .part write so interrupted/corrupt videos are never left with final filename
        let part_path = destination_file.with_extension(format!(
            "{}.part",
            destination_file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("tmp")
        ));
        fs::write(&part_path, &bytes).map_err(|e| format!("Failed to save file: {e}"))?;
        if let Err(e) = fs::rename(&part_path, destination_file) {
            let _ = fs::remove_file(&part_path);
            return Err(format!("Failed to finalize downloaded file: {e}"));
        }

        let now = Utc::now().to_rfc3339();
        let next_count = file.download_count.max(0) + 1;
        let _ = self.rest_patch(
            token,
            "files",
            &[("id", format!("eq.{}", file.id))],
            &json!({
                "last_downloaded_by": actor,
                "last_downloaded_at": now,
                "download_count": next_count
            }),
        );
        self.log_activity(
            token,
            "file",
            &file.id,
            "Downloaded file",
            actor,
            &format!("Total downloads: {next_count}"),
        );

        Ok(destination_file.to_string_lossy().to_string())
    }

    pub fn download_folder_as_zip(
        &self,
        token: &str,
        relative_path: &str,
        destination_zip: &Path,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<String, String> {
        let (folder, file_opt) = self.resolve_target(token, relative_path)?;
        if file_opt.is_some() {
            return Err("Target is not a folder.".into());
        }
        let files = self.fetch_folder_files_rows(token, &folder.id)?;
        let total = files.len();
        let _guard = ProgressGuard::start(
            progress,
            "download",
            format!("Downloading '{}.zip'", folder.name),
            total,
        );

        if let Some(parent) = destination_zip.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create destination dir: {e}"))?;
        }

        let zip_file =
            File::create(destination_zip).map_err(|e| format!("Cannot create zip: {e}"))?;
        let mut zip = ZipWriter::new(zip_file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        for (idx, f) in files.iter().enumerate() {
            if progress.is_cancelled() {
                drop(zip);
                let _ = fs::remove_file(destination_zip);
                return Err(CANCELLED_ERR.to_string());
            }
            progress.step(idx, total, &f.name);
            let bytes = self.storage_download_bytes(token, &f.storage_key)?;
            let entry_name = format!("{}/{}", folder.name, f.relative_in_folder);
            zip.start_file(entry_name, options)
                .map_err(|e| format!("Zip write error: {e}"))?;
            zip.write_all(&bytes)
                .map_err(|e| format!("Zip write error: {e}"))?;
            progress.step(idx + 1, total, &f.name);
        }
        zip.finish()
            .map_err(|e| format!("Failed to finalize zip: {e}"))?;

        let now = Utc::now().to_rfc3339();
        let next_count = folder.download_count.max(0) + 1;
        let _ = self.rest_patch(
            token,
            "folders",
            &[("id", format!("eq.{}", folder.id))],
            &json!({
                "last_downloaded_by": actor,
                "last_downloaded_at": now,
                "download_count": next_count
            }),
        );
        self.log_activity(
            token,
            "folder",
            &folder.id,
            "Downloaded as ZIP",
            actor,
            &format!("Total downloads: {next_count}"),
        );

        Ok(destination_zip.to_string_lossy().to_string())
    }

    pub fn download_folder_copy(
        &self,
        token: &str,
        relative_path: &str,
        destination_parent_dir: &Path,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<String, String> {
        let (folder, file_opt) = self.resolve_target(token, relative_path)?;
        if file_opt.is_some() {
            return Err("Target is not a folder.".into());
        }
        let files = self.fetch_folder_files_rows(token, &folder.id)?;
        let total = files.len();
        let _guard = ProgressGuard::start(
            progress,
            "download",
            format!("Saving folder '{}'", folder.name),
            total,
        );

        let dest_root = destination_parent_dir.join(&folder.name);
        fs::create_dir_all(&dest_root)
            .map_err(|e| format!("Cannot create destination folder: {e}"))?;

        for (idx, f) in files.iter().enumerate() {
            if progress.is_cancelled() {
                let _ = fs::remove_dir_all(&dest_root);
                return Err(CANCELLED_ERR.to_string());
            }
            progress.step(idx, total, &f.name);
            let bytes = self.download_and_verify_with_retry(
                token,
                &f.storage_key,
                f.size_bytes.max(0) as u64,
                &f.sha256,
                &f.name,
                progress,
            )?;
            let out_path = dest_root.join(&f.relative_in_folder);
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Cannot create subfolder: {e}"))?;
            }
            let part_path = out_path.with_extension(format!(
                "{}.part",
                out_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("tmp")
            ));
            fs::write(&part_path, &bytes)
                .map_err(|e| format!("Failed to write '{}': {e}", f.name))?;
            if let Err(e) = fs::rename(&part_path, &out_path) {
                let _ = fs::remove_file(&part_path);
                return Err(format!("Failed to finalize '{}': {e}", f.name));
            }
            progress.step(idx + 1, total, &f.name);
        }

        let now = Utc::now().to_rfc3339();
        let next_count = folder.download_count.max(0) + 1;
        let _ = self.rest_patch(
            token,
            "folders",
            &[("id", format!("eq.{}", folder.id))],
            &json!({
                "last_downloaded_by": actor,
                "last_downloaded_at": now,
                "download_count": next_count
            }),
        );
        self.log_activity(
            token,
            "folder",
            &folder.id,
            "Saved folder copy",
            actor,
            &format!("Total downloads: {next_count}"),
        );

        Ok(dest_root.to_string_lossy().to_string())
    }

    // ---------- Delete ----------
    pub fn delete_item(
        &self,
        token: &str,
        relative_path: &str,
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<DeleteResult, String> {
        self.delete_item_tracked(token, relative_path, actor, progress, None)
    }

    pub fn delete_item_tracked(
        &self,
        token: &str,
        relative_path: &str,
        actor: &str,
        progress: &ProgressTracker,
        del_queue: Option<&crate::upload_queue::UploadQueueManager>,
    ) -> Result<DeleteResult, String> {
        self.delete_item_tracked_with_snapshot(token, relative_path, actor, progress, del_queue, None)
    }

    pub fn delete_item_tracked_with_snapshot(
        &self,
        token: &str,
        relative_path: &str,
        actor: &str,
        progress: &ProgressTracker,
        del_queue: Option<&crate::upload_queue::UploadQueueManager>,
        snapshot_ids: Option<&[String]>,
    ) -> Result<DeleteResult, String> {
        let _guard = ProgressGuard::start(
            progress,
            "delete",
            format!("Deleting '{}'", relative_path),
            0,
        );
        let trimmed = relative_path.trim().replace('\\', "/");
        let trimmed = trimmed.trim_matches('/');
        if trimmed.contains('/') {
            let (root_name, sub_part) = split_folder_rel(trimmed);
            let folder = self
                .find_folder_by_name(token, &root_name)?
                .ok_or_else(|| format!("Folder '{}' not found.", root_name))?;
            let files = self.fetch_folder_files_rows(token, &folder.id)?;
            let sub_lower = sub_part.to_lowercase();
            let prefix_lower = format!("{sub_lower}/");
            let sub_rows: Vec<&SbFileRow> = files
                .iter()
                .filter(|f| {
                    f.relative_in_folder
                        .replace('\\', "/")
                        .to_lowercase()
                        .starts_with(&prefix_lower)
                })
                .collect();
            if !sub_rows.is_empty() {
                let total = sub_rows.len() + 1;
                let keys: Vec<String> = sub_rows
                    .iter()
                    .filter(|r| !is_folder_marker(r))
                    .map(|r| r.storage_key.clone())
                    .collect();

                let snap_ids: Vec<String> = sub_rows.iter().map(|r| r.id.clone()).collect();
                let del_job_id = del_queue.map(|qm| qm.save_delete_for_user(actor, relative_path, sub_rows.len(), snap_ids).id);
                let del_ctx = del_queue.zip(del_job_id.as_deref());

                // Phase 1: Soft-Delete (move to Google Drive Trash first — 100% undoable on Cancel)
                let (cancelled_soft, trashed_items) = self.gdrive_soft_trash_cancelable(
                    token,
                    &keys,
                    progress,
                    &format!("Trashing '{sub_part}'"),
                    del_ctx,
                );
                if cancelled_soft {
                    self.gdrive_untrash_with_progress(
                        token,
                        &trashed_items,
                        progress,
                        &format!("Restoring '{sub_part}'"),
                    );
                    if let Some(qm) = del_queue {
                        qm.clear_delete();
                    }
                    return Err(CANCELLED_ERR.to_string());
                }

                // Grace window before permanent delete when no Google Drive items were trashed
                if trashed_items.is_empty() {
                    progress.step(0, total, format!("Preparing to delete '{sub_part}' (click Cancel to keep all files)..."));
                    if progress.sleep_cancelable(2) {
                        if let Some(qm) = del_queue {
                            qm.clear_delete();
                        }
                        return Err(CANCELLED_ERR.to_string());
                    }
                }

                // Phase 2: Commit permanent delete
                if let Some((qm, jid)) = del_ctx {
                    qm.set_delete_phase(jid, "committing");
                }
                progress.step(0, total, format!("Permanently deleting '{sub_part}'..."));
                self.storage_delete_keys_with_progress(
                    token,
                    &keys,
                    progress,
                    &format!("Removing files in '{sub_part}'"),
                );
                let ids: Vec<String> = sub_rows.iter().map(|r| r.id.clone()).collect();
                for chunk in ids.chunks(50) {
                    let in_list = format!("in.({})", chunk.join(","));
                    let _ = self.rest_delete(
                        token,
                        "activity_log",
                        &[
                            ("target_type", "eq.file".into()),
                            ("target_id", in_list.clone()),
                        ],
                    );
                    let _ = self.rest_delete(token, "files", &[("id", in_list)]);
                }
                if let Some(qm) = del_queue {
                    qm.clear_delete();
                }
                let disp_name = sub_part
                    .rsplit('/')
                    .next()
                    .unwrap_or(&sub_part)
                    .to_string();
                let now = Utc::now().to_rfc3339();
                let _ = self.rest_patch(
                    token,
                    "folders",
                    &[("id", format!("eq.{}", folder.id))],
                    &json!({ "modified_by": actor, "modified_at": now }),
                );
                return Ok(DeleteResult {
                    item_type: "folder".into(),
                    name: disp_name.clone(),
                    relative_path: format!("{}/{}", folder.name, sub_part),
                    message: format!("Deleted subfolder '{}'.", disp_name),
                });
            }
        }
        let (folder, file_opt) = self.resolve_target(token, relative_path)?;
        match file_opt {
            None => {
                let all_files = self.fetch_folder_files_rows(token, &folder.id)?;
                // Snapshot Delete: when resuming an interrupted delete, only delete the exact
                // snapshotted file IDs — keeping any new files added by a friend while offline!
                let (files, kept_friend_files): (Vec<SbFileRow>, usize) = match snapshot_ids {
                    Some(snap) if !snap.is_empty() => {
                        let snap_set: std::collections::HashSet<&str> =
                            snap.iter().map(|s| s.as_str()).collect();
                        let mut to_del = Vec::new();
                        let mut kept = 0usize;
                        for f in all_files {
                            if snap_set.contains(f.id.as_str()) {
                                to_del.push(f);
                            } else if !is_folder_marker(&f) {
                                kept += 1;
                            }
                        }
                        (to_del, kept)
                    }
                    _ => (all_files, 0),
                };
                let total = files.len() + 2;
                let keys: Vec<String> = files
                    .iter()
                    .filter(|f| !is_folder_marker(f))
                    .map(|f| f.storage_key.clone())
                    .collect();

                let snap_ids: Vec<String> = files.iter().map(|f| f.id.clone()).collect();
                let del_job_id = del_queue.map(|qm| qm.save_delete_for_user(actor, &folder.name, files.len(), snap_ids).id);
                let del_ctx = del_queue.zip(del_job_id.as_deref());

                // Phase 1: Soft-Delete (move to Google Drive Trash first — 100% undoable on Cancel)
                let (cancelled_soft, trashed_items) = self.gdrive_soft_trash_cancelable(
                    token,
                    &keys,
                    progress,
                    &format!("Trashing '{}'", folder.name),
                    del_ctx,
                );
                if cancelled_soft {
                    self.gdrive_untrash_with_progress(
                        token,
                        &trashed_items,
                        progress,
                        &format!("Restoring '{}'", folder.name),
                    );
                    if let Some(qm) = del_queue {
                        qm.clear_delete();
                    }
                    return Err(CANCELLED_ERR.to_string());
                }

                // Grace window before permanent delete when no Google Drive items were trashed
                if trashed_items.is_empty() && !files.is_empty() {
                    progress.step(0, total, format!("Preparing to delete '{}' (click Cancel to keep all files)...", folder.name));
                    if progress.sleep_cancelable(2) {
                        if let Some(qm) = del_queue {
                            qm.clear_delete();
                        }
                        return Err(CANCELLED_ERR.to_string());
                    }
                }

                // Phase 2: Commit permanent delete
                if let Some((qm, jid)) = del_ctx {
                    qm.set_delete_phase(jid, "committing");
                }
                progress.step(0, total, "Permanently removing files from cloud storage...");
                self.storage_delete_keys_with_progress(
                    token,
                    &keys,
                    progress,
                    &format!("Deleting '{}'", folder.name),
                );
                // Only remove the folder itself if NO friend files remain
                if kept_friend_files == 0 && self.config.storage_provider == "gdrive" {
                    self.gdrive_delete_folder(token, "*", &folder.name, false);
                }
                progress.step(files.len(), total, "Cleaning activity logs...");

                let ids: Vec<String> = files.iter().map(|f| f.id.clone()).collect();
                for chunk in ids.chunks(50) {
                    let in_list = format!("in.({})", chunk.join(","));
                    let _ = self.rest_delete(
                        token,
                        "activity_log",
                        &[
                            ("target_type", "eq.file".into()),
                            ("target_id", in_list.clone()),
                        ],
                    );
                    if kept_friend_files > 0 {
                        let _ = self.rest_delete(token, "files", &[("id", in_list)]);
                    }
                }
                let msg = if kept_friend_files > 0 {
                    let now = Utc::now().to_rfc3339();
                    let _ = self.rest_patch(
                        token,
                        "folders",
                        &[("id", format!("eq.{}", folder.id))],
                        &json!({ "modified_by": actor, "modified_at": now }),
                    );
                    format!(
                        "Removed {} snapshotted file(s) from '{}'. Kept {} newer file(s) added while offline.",
                        files.len(),
                        folder.name,
                        kept_friend_files
                    )
                } else {
                    let _ = self.rest_delete(
                        token,
                        "activity_log",
                        &[
                            ("target_type", "eq.folder".into()),
                            ("target_id", format!("eq.{}", folder.id)),
                        ],
                    );
                    progress.step(files.len() + 1, total, &folder.name);
                    self.rest_delete(token, "folders", &[("id", format!("eq.{}", folder.id))])?;
                    format!("Deleted folder '{}' from Supabase.", folder.name)
                };
                if let Some(qm) = del_queue {
                    qm.clear_delete();
                }
                progress.step(total, total, &folder.name);

                Ok(DeleteResult {
                    item_type: "folder".into(),
                    name: folder.name.clone(),
                    relative_path: folder.name.clone(),
                    message: msg,
                })
            }
            Some(file) => {
                progress.step(0, 2, &file.name);
                self.storage_delete_keys(token, &[file.storage_key.clone()]);
                progress.step(1, 2, "Updating database...");
                let _ = self.rest_delete(
                    token,
                    "activity_log",
                    &[
                        ("target_type", "eq.file".into()),
                        ("target_id", format!("eq.{}", file.id)),
                    ],
                );
                self.rest_delete(token, "files", &[("id", format!("eq.{}", file.id))])?;

                let now = Utc::now().to_rfc3339();
                let _ = self.rest_patch(
                    token,
                    "folders",
                    &[("id", format!("eq.{}", folder.id))],
                    &json!({ "modified_by": actor, "modified_at": now }),
                );
                self.log_activity(
                    token,
                    "folder",
                    &folder.id,
                    "Deleted file",
                    actor,
                    &format!("Removed '{}'", file.name),
                );
                progress.step(2, 2, &file.name);

                Ok(DeleteResult {
                    item_type: "file".into(),
                    name: file.name.clone(),
                    relative_path: format!("{}/{}", folder.name, file.relative_in_folder),
                    message: format!("Deleted file '{}' from Supabase.", file.name),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_storage_key_handles_legacy_multi_gdrive_and_supabase() {
        assert_eq!(
            parse_storage_key("gdrive:abc123"),
            StorageTarget::GDrive {
                account_id: "1".into(),
                file_id: "abc123".into(),
            }
        );
        assert_eq!(
            parse_storage_key("gdrive:2:xyz789"),
            StorageTarget::GDrive {
                account_id: "2".into(),
                file_id: "xyz789".into(),
            }
        );
        assert_eq!(
            parse_storage_key("folder-uuid/file-uuid.dwg"),
            StorageTarget::Supabase {
                key: "folder-uuid/file-uuid.dwg".into(),
            }
        );
    }

    #[test]
    fn upload_pool_option_b_affinity_and_spillover_trace() {
        let mb = 1024 * 1024;
        let file_size = 10 * mb;

        // Drive 1 full, Drive 2 fits exactly 2 files (20 MB + 5 MB safety buffer), Supabase has 1 GB
        let mut pool = UploadPool {
            drives: vec![
                PoolDrive {
                    id: "1".into(),
                    label: "Google Drive #1".into(),
                    free_bytes: 0,
                    available: true,
                },
                PoolDrive {
                    id: "2".into(),
                    label: "Google Drive #2".into(),
                    free_bytes: 25 * mb,
                    available: true,
                },
            ],
            supabase_free_bytes: 1024 * mb,
            supabase_available: true,
            supabase_max_file_bytes: Some(50 * mb),
            folder_affinity_drive: None,
        };

        // File 1 -> Drive 1 skipped, lands on Drive 2
        let t1 = pool.ordered_targets(file_size);
        assert_eq!(
            t1[0],
            PoolTarget::GDrive {
                account_id: "2".into(),
                label: "Google Drive #2".into()
            }
        );
        pool.record_success(&t1[0], file_size);
        assert_eq!(pool.folder_affinity_drive.as_deref(), Some("2"));

        // File 2 -> Drive 2 affinity still fits (15 MB left >= 10 MB + 5 MB)
        let t2 = pool.ordered_targets(file_size);
        assert_eq!(
            t2[0],
            PoolTarget::GDrive {
                account_id: "2".into(),
                label: "Google Drive #2".into()
            }
        );
        pool.record_success(&t2[0], file_size);

        // File 3 -> Drive 2 now has 5 MB left (< 15 MB), spills cleanly to Supabase
        let t3 = pool.ordered_targets(file_size);
        assert_eq!(t3, vec![PoolTarget::Supabase]);

        // Oversized 60 MB file rejected by Supabase Free 50 MB cap
        let t_big = pool.ordered_targets(60 * mb);
        assert!(t_big.is_empty());
    }

    #[test]
    fn classify_http_error_distinguishes_rate_limits_quota_and_file_size() {
        // Google Drive 403 rate limits MUST retry (Transient), never disable the whole Drive!
        assert!(matches!(
            SupabaseBackend::classify_http_error(
                403,
                "userRateLimitExceeded: User rate limit exceeded".into()
            ),
            UploadAttemptError::Transient(_)
        ));
        assert!(matches!(
            SupabaseBackend::classify_http_error(429, "Too Many Requests".into()),
            UploadAttemptError::Transient(_)
        ));
        // Generic per-minute quotaExceeded is Transient, while storageQuotaExceeded is QuotaFull
        assert!(matches!(
            SupabaseBackend::classify_http_error(403, "quotaExceeded".into()),
            UploadAttemptError::Transient(_)
        ));
        assert!(matches!(
            SupabaseBackend::classify_http_error(507, "storageQuotaExceeded".into()),
            UploadAttemptError::QuotaFull(_)
        ));
        // Single oversized file must not disable Supabase for smaller files
        assert!(matches!(
            SupabaseBackend::classify_http_error(413, "Payload too large".into()),
            UploadAttemptError::FileTooLarge(_)
        ));
        // True auth failure is Permanent
        assert!(matches!(
            SupabaseBackend::classify_http_error(401, "Unauthorized".into()),
            UploadAttemptError::Permanent(_)
        ));
    }

    #[test]
    fn parse_gdrive_range_end_reads_last_byte() {
        assert_eq!(
            SupabaseBackend::parse_gdrive_range_end("bytes=0-8388607"),
            Some(8388607)
        );
        assert_eq!(
            SupabaseBackend::parse_gdrive_range_end("bytes=0-0"),
            Some(0)
        );
        assert_eq!(SupabaseBackend::parse_gdrive_range_end("invalid"), None);
    }
}
