use chrono::{DateTime, Local, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write;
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
    build_storage_usage, format_size, hash_file, make_storage_breakdown, snapshot_folder,
    validate_folder_name, DeleteResult, DiffFileEntry, FileItem, FileUploadResult, FolderItem,
    FolderUploadInspection, FolderUploadResult, ItemMetadata, StorageBreakdown, StorageUsage,
};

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
    pub user: PublicUser,
}

#[derive(Debug, Clone, Default)]
struct GDriveInfo {
    root_folder_name: String,
    account_name: String,
    account_email: String,
}

pub struct SupabaseBackend {
    pub config: SupabaseConfig,
    http: Client,
    sessions: Mutex<HashMap<String, SupabaseSession>>,
    gdrive_info: Mutex<Option<GDriveInfo>>,
}

#[derive(Debug, Deserialize)]
struct SbFolderRow {
    id: String,
    name: String,
    #[allow(dead_code)]
    normalized_name: String,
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
            .timeout(Duration::from_secs(120))
            .build()
            .expect("Failed to initialize HTTP client");
        Self {
            config,
            http,
            sessions: Mutex::new(HashMap::new()),
            gdrive_info: Mutex::new(None),
        }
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

        let resp = self
            .http
            .post(format!("{}/auth/v1/signup", self.config.url))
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
                return Err(
                    "Account created! Please check your email to confirm your account (or disable 'Confirm email' in Supabase Auth -> Providers -> Email), then Sign In."
                        .into(),
                );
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

        self.sessions.lock().unwrap().insert(
            access_token.clone(),
            SupabaseSession {
                access_token: access_token.clone(),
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

        self.sessions.lock().unwrap().insert(
            access_token.clone(),
            SupabaseSession {
                access_token: access_token.clone(),
                user: public_user.clone(),
            },
        );

        Ok(AuthResponse {
            token: access_token,
            user: public_user,
        })
    }

    pub fn get_session(&self, token: &str) -> Option<SupabaseSession> {
        self.sessions.lock().unwrap().get(token).cloned()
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

    fn fetch_gdrive_info(&self, token: &str) -> GDriveInfo {
        if let Some(cached) = self.gdrive_info.lock().unwrap().clone() {
            return cached;
        }
        let mut info = GDriveInfo::default();
        if let Ok(resp) = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "action": "info" }))
            .send()
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>() {
                    info.root_folder_name = v
                        .get("root_folder_name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    info.account_name = v
                        .get("account_name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    info.account_email = v
                        .get("account_email")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    *self.gdrive_info.lock().unwrap() = Some(info.clone());
                }
            }
        }
        info
    }

    fn format_gdrive_label(&self, info: &GDriveInfo) -> String {
        let mut parts = Vec::new();
        if !info.root_folder_name.is_empty() {
            parts.push(info.root_folder_name.clone());
        }
        if !info.account_name.is_empty() && !info.account_email.is_empty() {
            parts.push(format!("{} <{}>", info.account_name, info.account_email));
        } else if !info.account_email.is_empty() {
            parts.push(info.account_email.clone());
        } else if !info.account_name.is_empty() {
            parts.push(info.account_name.clone());
        }
        if parts.is_empty() {
            "Google Drive".into()
        } else {
            format!("Google Drive ({})", parts.join(" — "))
        }
    }

    fn format_gdrive_path(&self, info: &GDriveInfo, rel: &str) -> String {
        if info.root_folder_name.is_empty() {
            format!("Google Drive / {rel}")
        } else {
            format!("Google Drive / {} / {rel}", info.root_folder_name)
        }
    }

    fn gdrive_ensure_folder(&self, token: &str, folder_path: &str) -> Result<(), String> {
        let resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "create-folder",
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

    fn gdrive_delete_folder(&self, token: &str, folder_name: &str) {
        let _ = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "delete-folder",
                "folder_name": folder_name
            }))
            .send();
    }

    fn gdrive_upload_file(
        &self,
        token: &str,
        local_path: &Path,
        file_name: &str,
        folder_path: &str,
    ) -> Result<String, String> {
        let content_type = guess_content_type(file_name);

        // 1. Ask Edge Function to open a Google Drive resumable upload session inside folder_path
        let init_resp = self
            .http
            .post(self.gdrive_proxy_url())
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "action": "create-upload-url",
                "file_name": file_name,
                "folder_path": folder_path,
                "content_type": content_type
            }))
            .send()
            .map_err(|e| format!("Google Drive proxy network error: {e}"))?;

        let init_status = init_resp.status().as_u16();
        let init_text = init_resp.text().unwrap_or_default();
        if init_status >= 400 {
            return Err(parse_supabase_error(&init_text, init_status));
        }

        let init_json: Value = serde_json::from_str(&init_text)
            .map_err(|_| "Invalid response from gdrive-proxy.".to_string())?;
        let upload_url = init_json
            .get("upload_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing upload_url from gdrive-proxy.".to_string())?;

        // 2. Upload file bytes directly to Google Drive resumable session URL
        let bytes =
            fs::read(local_path).map_err(|e| format!("Failed to read '{}': {e}", file_name))?;
        let put_resp = self
            .http
            .put(upload_url)
            .header("Content-Type", content_type)
            .body(bytes)
            .send()
            .map_err(|e| format!("Google Drive upload error: {e}"))?;

        let put_status = put_resp.status().as_u16();
        let put_text = put_resp.text().unwrap_or_default();
        if put_status >= 400 {
            return Err(format!(
                "Google Drive upload failed (HTTP {put_status}): {put_text}"
            ));
        }

        let put_json: Value = serde_json::from_str(&put_text)
            .map_err(|_| "Unexpected response from Google Drive upload.".to_string())?;
        let file_id = put_json
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Google Drive did not return a file ID.".to_string())?;

        Ok(format!("gdrive:{file_id}"))
    }

    fn storage_upload_file(
        &self,
        token: &str,
        storage_key: &str,
        local_path: &Path,
        file_name: &str,
    ) -> Result<(), String> {
        let bytes =
            fs::read(local_path).map_err(|e| format!("Failed to read '{}': {e}", file_name))?;
        let resp = self
            .http
            .post(format!(
                "{}/storage/v1/object/{}/{}",
                self.config.url, self.config.bucket, storage_key
            ))
            .header("apikey", &self.config.anon_key)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", guess_content_type(file_name))
            .header("x-upsert", "true")
            .body(bytes)
            .send()
            .map_err(|e| format!("Storage upload network error: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        if status >= 400 {
            return Err(parse_supabase_error(&text, status));
        }
        Ok(())
    }

    fn storage_download_bytes(&self, token: &str, storage_key: &str) -> Result<Vec<u8>, String> {
        if let Some(gdrive_id) = storage_key.strip_prefix("gdrive:") {
            let resp = self
                .http
                .post(self.gdrive_proxy_url())
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({
                    "action": "download",
                    "file_id": gdrive_id
                }))
                .send()
                .map_err(|e| format!("Google Drive download network error: {e}"))?;
            let status = resp.status().as_u16();
            if status >= 400 {
                let text = resp.text().unwrap_or_default();
                return Err(parse_supabase_error(&text, status));
            }
            return resp
                .bytes()
                .map(|b| b.to_vec())
                .map_err(|e| format!("Failed to read Google Drive bytes: {e}"));
        }

        let resp = self
            .http
            .get(format!(
                "{}/storage/v1/object/{}/{}",
                self.config.url, self.config.bucket, storage_key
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

    fn storage_delete_keys(&self, token: &str, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let mut gdrive_ids = Vec::new();
        let mut sb_keys = Vec::new();
        for k in keys {
            if let Some(gid) = k.strip_prefix("gdrive:") {
                gdrive_ids.push(gid.to_string());
            } else {
                sb_keys.push(k.clone());
            }
        }

        if !gdrive_ids.is_empty() {
            let _ = self
                .http
                .post(self.gdrive_proxy_url())
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({
                    "action": "delete",
                    "file_ids": gdrive_ids
                }))
                .send();
        }

        if !sb_keys.is_empty() {
            let _ = self
                .http
                .delete(format!(
                    "{}/storage/v1/object/{}",
                    self.config.url, self.config.bucket
                ))
                .header("apikey", &self.config.anon_key)
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({ "prefixes": sb_keys }))
                .send();
        }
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

    pub fn get_storage_usage(&self, token: &str) -> Result<StorageUsage, String> {
        let folders = self.fetch_all_folders(token)?;
        let files = self.fetch_all_files(token)?;

        let mut sb_used_bytes: u64 = 0;
        let mut sb_file_count: usize = 0;
        let mut gd_file_count: usize = 0;
        for f in &files {
            if f.storage_key.starts_with("gdrive:") {
                gd_file_count += 1;
            } else {
                sb_file_count += 1;
                sb_used_bytes += f.size_bytes.max(0) as u64;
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
        let mut gdrive_primary: Option<(u64, u64, String)> = None;

        if self.config.storage_provider == "gdrive" || gd_file_count > 0 {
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
                        let used = v.get("used_bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                        let limit = v
                            .get("limit_bytes")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(15 * 1024 * 1024 * 1024);
                        let info = GDriveInfo {
                            root_folder_name: v
                                .get("root_folder_name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string(),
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
                        };
                        if !info.root_folder_name.is_empty() || !info.account_email.is_empty() {
                            *self.gdrive_info.lock().unwrap() = Some(info.clone());
                        }
                        let plan_label = if !info.root_folder_name.is_empty() {
                            format!("Google Drive ({})", info.root_folder_name)
                        } else {
                            "Google Drive Storage".into()
                        };
                        let subtitle = if !info.account_name.is_empty()
                            && !info.account_email.is_empty()
                        {
                            format!("{} <{}>", info.account_name, info.account_email)
                        } else if !info.account_email.is_empty() {
                            info.account_email.clone()
                        } else {
                            "Connected Google Drive".into()
                        };
                        storages.push(make_storage_breakdown(
                            "gdrive",
                            plan_label.clone(),
                            subtitle,
                            !sb_active,
                            used,
                            limit,
                            gd_file_count,
                        ));
                        if !sb_active {
                            gdrive_primary = Some((used, limit, plan_label));
                        }
                    }
                }
            }
        }

        storages.push(sb_breakdown);

        if let Some((used, limit, plan_label)) = gdrive_primary {
            return Ok(build_storage_usage(
                used,
                limit,
                files.len(),
                folders.len(),
                plan_label,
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

    // ---------- Public Drive API ----------
    pub fn list_root_folders(&self, token: &str) -> Result<Vec<FolderItem>, String> {
        let folders = self.fetch_all_folders(token)?;
        let files = self.fetch_all_files(token)?;

        let mut stats: HashMap<String, (usize, u64)> = HashMap::new();
        for f in &files {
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

    pub fn list_folder_files(&self, token: &str, folder_name: &str) -> Result<Vec<FileItem>, String> {
        let folder = self
            .find_folder_by_name(token, folder_name)?
            .ok_or_else(|| format!("Folder '{}' not found.", folder_name))?;
        let rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let mut items: Vec<FileItem> = rows
            .iter()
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

        let now = Utc::now().to_rfc3339();
        let mut created: Vec<SbFolderRow> = self.rest_post(
            token,
            "folders",
            &json!({
                "name": clean,
                "normalized_name": normalize_text(&clean),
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
        if self.config.storage_provider == "gdrive" {
            let _ = self.gdrive_ensure_folder(token, &row.name);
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
                let has_gdrive = file_rows.iter().any(|r| r.storage_key.starts_with("gdrive:"));
                let has_supabase = file_rows
                    .iter()
                    .any(|r| !r.storage_key.starts_with("gdrive:"));
                let is_gdrive_folder =
                    has_gdrive || (file_rows.is_empty() && self.config.storage_provider == "gdrive");

                let (storage_location, full_path) = if is_gdrive_folder && has_supabase {
                    let info = self.fetch_gdrive_info(token);
                    (
                        format!(
                            "{} & Supabase Storage ({})",
                            self.format_gdrive_label(&info),
                            self.config.bucket
                        ),
                        format!(
                            "{}\nSupabase / {} / {}",
                            self.format_gdrive_path(&info, &folder.name),
                            self.config.bucket,
                            folder.name
                        ),
                    )
                } else if is_gdrive_folder {
                    let info = self.fetch_gdrive_info(token);
                    (
                        self.format_gdrive_label(&info),
                        self.format_gdrive_path(&info, &folder.name),
                    )
                } else {
                    (
                        format!("Supabase Storage ({})", self.config.bucket),
                        format!("Supabase / {} / {}", self.config.bucket, folder.name),
                    )
                };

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
                let (storage_location, full_path) = if file.storage_key.starts_with("gdrive:") {
                    let info = self.fetch_gdrive_info(token);
                    (
                        self.format_gdrive_label(&info),
                        self.format_gdrive_path(&info, &rel_path),
                    )
                } else {
                    (
                        format!("Supabase Storage ({})", self.config.bucket),
                        format!("Supabase / {} / {}", self.config.bucket, rel_path),
                    )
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
    ) -> Result<FolderUploadInspection, String> {
        if !source_folder.exists() || !source_folder.is_dir() {
            return Err("Selected source is not a valid folder.".into());
        }
        let folder_name = source_folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| "Cannot determine folder name.".to_string())?;

        let src_snap = snapshot_folder(source_folder)?;
        let existing_opt = self.find_folder_by_name(token, &folder_name)?;

        let existing = match existing_opt {
            None => {
                let new_files = src_snap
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
                    total_source_files: src_snap.len(),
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

        for (key, (rel, sz, hash)) in &src_snap {
            match dst_snap.get(key) {
                None => new_files.push(DiffFileEntry {
                    relative_path: rel.clone(),
                    size_bytes: *sz,
                    size_human: format_size(*sz),
                    existing_size_bytes: None,
                    existing_size_human: None,
                }),
                Some((_, ex_sz, ex_hash)) if ex_hash == hash => {
                    identical_files.push(DiffFileEntry {
                        relative_path: rel.clone(),
                        size_bytes: *sz,
                        size_human: format_size(*sz),
                        existing_size_bytes: Some(*ex_sz),
                        existing_size_human: Some(format_size(*ex_sz)),
                    })
                }
                Some((_, ex_sz, _)) => modified_files.push(DiffFileEntry {
                    relative_path: rel.clone(),
                    size_bytes: *sz,
                    size_human: format_size(*sz),
                    existing_size_bytes: Some(*ex_sz),
                    existing_size_human: Some(format_size(*ex_sz)),
                }),
            }
        }

        for (key, (rel, sz, _)) in &dst_snap {
            if !src_snap.contains_key(key) {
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
            let plural = if src_snap.len() == 1 { "file" } else { "files" };
            return Ok(FolderUploadInspection {
                status: "exact_duplicate".into(),
                source_path: source_folder.to_string_lossy().to_string(),
                folder_name,
                existing_folder_name: Some(existing.name.clone()),
                message: format!(
                    "Folder '{}' with these exact {} ({}) already exists in Supabase.",
                    existing.name,
                    plural,
                    src_snap.len()
                ),
                total_source_files: src_snap.len(),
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
            total_source_files: src_snap.len(),
            new_files,
            modified_files,
            existing_only_files,
            identical_files,
        })
    }

    fn upload_single_file_record(
        &self,
        token: &str,
        folder_id: &str,
        folder_name: &str,
        local_file: &Path,
        rel_in_folder: &str,
        actor: &str,
        action_label: &str,
    ) -> Result<String, String> {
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
        let now = Utc::now().to_rfc3339();

        let storage_key = if self.config.storage_provider == "gdrive" {
            // Preserve nested subfolder structure if rel_in_folder contains subdirectories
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
            self.gdrive_upload_file(token, local_file, &file_name, &gdrive_folder_path)?
        } else {
            let key = make_storage_key(folder_id, &file_id, &ext);
            self.storage_upload_file(token, &key, local_file, &file_name)?;
            key
        };

        let ins = self.rest_post_unit(
            token,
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
            self.storage_delete_keys(token, &[storage_key]);
            return Err(e);
        }

        self.log_activity(
            token,
            "file",
            &file_id,
            action_label,
            actor,
            &format!("In folder '{}'", folder_name),
        );
        Ok(format!("{folder_name}/{rel_in_folder}"))
    }

    pub fn apply_folder_upload(
        &self,
        token: &str,
        source_folder: &Path,
        mode: &str,
        actor: &str,
        progress: &ProgressTracker,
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

                if self.config.storage_provider == "gdrive" {
                    let _ = self.gdrive_ensure_folder(token, &folder.name);
                }

                let total = source_files.len();
                let mut copied_paths = Vec::new();
                for (idx, (local_path, rel)) in source_files.iter().enumerate() {
                    progress.step(idx, total, rel);
                    let full_rel = self.upload_single_file_record(
                        token,
                        &folder.id,
                        &folder.name,
                        local_path,
                        rel,
                        actor,
                        "Uploaded file",
                    )?;
                    copied_paths.push(full_rel);
                    progress.step(idx + 1, total, rel);
                }

                let copied = copied_paths.len();
                self.log_activity(
                    token,
                    "folder",
                    &folder.id,
                    "Uploaded folder",
                    actor,
                    &format!("Uploaded {} file(s)", copied),
                );

                Ok(FolderUploadResult {
                    folder_name: folder.name.clone(),
                    mode: mode.into(),
                    copied_files: copied,
                    copied_relative_paths: copied_paths,
                    message: format!("Uploaded folder '{}' ({} file(s)).", folder.name, copied),
                })
            }
            "replace" => {
                let folder = match existing_opt {
                    Some(ex) => {
                        progress.step(0, source_files.len(), "Removing old files...");
                        let old_files = self.fetch_folder_files_rows(token, &ex.id)?;
                        let keys: Vec<String> =
                            old_files.iter().map(|f| f.storage_key.clone()).collect();
                        self.storage_delete_keys(token, &keys);
                        self.rest_delete(token, "files", &[("folder_id", format!("eq.{}", ex.id))])?;
                        self.rest_patch(
                            token,
                            "folders",
                            &[("id", format!("eq.{}", ex.id))],
                            &json!({
                                "uploaded_by": actor,
                                "uploaded_at": now,
                                "modified_by": actor,
                                "modified_at": now
                            }),
                        )?;
                        ex
                    }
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
                        rows.pop()
                            .ok_or_else(|| "Failed to create folder.".to_string())?
                    }
                };

                let total = source_files.len();
                let mut copied_paths = Vec::new();
                for (idx, (local_path, rel)) in source_files.iter().enumerate() {
                    progress.step(idx, total, rel);
                    let full_rel = self.upload_single_file_record(
                        token,
                        &folder.id,
                        &folder.name,
                        local_path,
                        rel,
                        actor,
                        "Uploaded (folder replaced)",
                    )?;
                    copied_paths.push(full_rel);
                    progress.step(idx + 1, total, rel);
                }

                let copied = copied_paths.len();
                self.log_activity(
                    token,
                    "folder",
                    &folder.id,
                    "Replaced folder",
                    actor,
                    &format!("Replaced with {} file(s)", copied),
                );

                Ok(FolderUploadResult {
                    folder_name: folder.name.clone(),
                    mode: mode.into(),
                    copied_files: copied,
                    copied_relative_paths: copied_paths,
                    message: format!(
                        "Replaced folder '{}' with the uploaded folder ({} file(s)).",
                        folder.name, copied
                    ),
                })
            }
            "add_new" => {
                let folder = existing_opt
                    .ok_or_else(|| format!("Folder '{}' not found.", folder_name))?;
                let existing_files = self.fetch_folder_files_rows(token, &folder.id)?;
                let existing_keys: std::collections::HashSet<String> = existing_files
                    .into_iter()
                    .map(|f| f.relative_in_folder.to_lowercase())
                    .collect();

                let to_add: Vec<(PathBuf, String)> = source_files
                    .into_iter()
                    .filter(|(_, rel)| !existing_keys.contains(&rel.to_lowercase()))
                    .collect();
                let total = to_add.len();

                let mut copied_paths = Vec::new();
                for (idx, (local_path, rel)) in to_add.iter().enumerate() {
                    progress.step(idx, total, rel);
                    let full_rel = self.upload_single_file_record(
                        token,
                        &folder.id,
                        &folder.name,
                        local_path,
                        rel,
                        actor,
                        "Uploaded file",
                    )?;
                    copied_paths.push(full_rel);
                    progress.step(idx + 1, total, rel);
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

                let msg = if copied == 0 {
                    format!(
                        "No new files were added to '{}' (all uploaded file names already exist).",
                        folder.name
                    )
                } else {
                    format!("Added {} new file(s) into folder '{}'.", copied, folder.name)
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

    pub fn upload_files_to_folder(
        &self,
        token: &str,
        folder_name: &str,
        source_files: &[PathBuf],
        actor: &str,
        progress: &ProgressTracker,
    ) -> Result<FileUploadResult, String> {
        let trimmed = folder_name.trim();
        if trimmed.is_empty() {
            return Err("You must open a folder first before uploading files.".into());
        }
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
            .find_folder_by_name(token, trimmed)?
            .ok_or_else(|| format!("Target folder '{}' does not exist.", trimmed))?;

        let existing_rows = self.fetch_folder_files_rows(token, &folder.id)?;
        let mut existing_names: Vec<String> = existing_rows
            .into_iter()
            .map(|f| f.relative_in_folder.to_lowercase())
            .collect();

        let mut uploaded = Vec::new();
        let mut already_exists = Vec::new();

        for (idx, src) in valid_files.iter().enumerate() {
            let file_name = match src.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            progress.step(idx, total, &file_name);
            let lower = file_name.to_lowercase();
            if existing_names.contains(&lower) {
                already_exists.push(file_name);
                progress.step(idx + 1, total, "Skipped duplicate");
                continue;
            }

            self.upload_single_file_record(
                token,
                &folder.id,
                &folder.name,
                src,
                &file_name,
                actor,
                "Uploaded file",
            )?;
            existing_names.push(lower);
            uploaded.push(file_name.clone());
            progress.step(idx + 1, total, &file_name);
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

        let message = match (uploaded.len(), already_exists.len()) {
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

        Ok(FileUploadResult {
            folder_name: folder.name,
            uploaded,
            already_exists,
            message,
        })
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

        let bytes = self.storage_download_bytes(token, &file.storage_key)?;
        if let Some(parent) = destination_file.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create destination dir: {e}"))?;
        }
        fs::write(destination_file, bytes).map_err(|e| format!("Failed to save file: {e}"))?;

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
            progress.step(idx, total, &f.name);
            let bytes = self.storage_download_bytes(token, &f.storage_key)?;
            let out_path = dest_root.join(&f.relative_in_folder);
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Cannot create subfolder: {e}"))?;
            }
            fs::write(&out_path, bytes)
                .map_err(|e| format!("Failed to write '{}': {e}", f.name))?;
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
        let _guard = ProgressGuard::start(
            progress,
            "delete",
            format!("Deleting '{}'", relative_path),
            0,
        );
        let (folder, file_opt) = self.resolve_target(token, relative_path)?;
        match file_opt {
            None => {
                let files = self.fetch_folder_files_rows(token, &folder.id)?;
                let total = files.len() + 2;
                progress.step(0, total, "Removing files from cloud storage...");

                let keys: Vec<String> = files.iter().map(|f| f.storage_key.clone()).collect();
                self.storage_delete_keys(token, &keys);
                if self.config.storage_provider == "gdrive" {
                    self.gdrive_delete_folder(token, &folder.name);
                }
                progress.step(files.len(), total, "Cleaning activity logs...");

                for f in &files {
                    let _ = self.rest_delete(
                        token,
                        "activity_log",
                        &[
                            ("target_type", "eq.file".into()),
                            ("target_id", format!("eq.{}", f.id)),
                        ],
                    );
                }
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
                progress.step(total, total, &folder.name);

                Ok(DeleteResult {
                    item_type: "folder".into(),
                    name: folder.name.clone(),
                    relative_path: folder.name.clone(),
                    message: format!("Deleted folder '{}' from Supabase.", folder.name),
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
