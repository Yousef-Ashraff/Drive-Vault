use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use url::Url;

use crate::access_control::AccessControlManager;
use crate::auth::{AuthManager, PublicUser};
use crate::clipboard::read_clipboard_paths;
use crate::logger;
use crate::metadata::MetadataStore;
use crate::progress::{OwnedTaskGuard, ProgressGuard, ProgressTracker, TaskManager};
use crate::search::{suggest_items, HistoryManager};
use crate::storage::{
    apply_folder_upload, create_folder, create_folder_at, delete_item, download_file_to,
    download_folder_as_zip, download_folder_copy, enrich_files_with_audit,
    enrich_folders_with_audit, enrich_metadata_with_audit, get_local_storage_usage, get_metadata,
    inspect_folder_upload, list_folder_contents, list_root_folders, upload_files_to_folder,
};
use crate::supabase::{SupabaseBackend, CANCELLED_ERR};
use crate::undo::{UndoAction, UndoManager};
use crate::upload_queue::{PendingFileEntry, UploadQueueManager};
use crate::win_shell;

const INDEX_HTML: &str = include_str!("../ui/index.html");

pub struct AppState {
    pub data_dir: PathBuf,
    pub auth: AuthManager,
    pub history: HistoryManager,
    pub metadata: MetadataStore,
    pub supabase: Option<SupabaseBackend>,
    pub progress: ProgressTracker,
    pub tasks: TaskManager,
    pub undo: UndoManager,
    pub upload_queue: UploadQueueManager,
    pub access: AccessControlManager,
}

#[derive(Deserialize)]
struct SignUpReq {
    username: String,
    email: String,
    password: String,
}

#[derive(Deserialize)]
struct SignInReq {
    identifier: String,
    password: String,
}

#[derive(Deserialize)]
struct ForgotPasswordReq {
    identifier: String,
}

#[derive(Deserialize)]
struct ResetPasswordReq {
    identifier: String,
    recovery_input: String,
    new_password: String,
}

#[derive(Deserialize)]
struct CreateFolderReq {
    name: String,
    #[serde(default)]
    parent_path: String,
}

#[derive(Deserialize)]
struct UploadFolderIntoParentReq {
    parent_path: String,
    source_path: String,
}

#[derive(Deserialize)]
struct PickFolderIntoParentReq {
    parent_path: String,
}

#[derive(Deserialize)]
struct RecordRecentReq {
    query: String,
    item_type: Option<String>,
    relative_path: Option<String>,
}

#[derive(Deserialize)]
struct ApplyFolderUploadReq {
    source_path: String,
    mode: String,
}

#[derive(Deserialize)]
struct InspectFolderPathReq {
    source_path: String,
}

#[derive(Deserialize)]
struct PickFilesUploadReq {
    folder_path: String,
}

#[derive(Deserialize)]
struct UploadFilePathsReq {
    folder_path: String,
    source_paths: Vec<String>,
}

#[derive(Deserialize)]
struct DownloadReq {
    path: String,
    format: Option<String>, // "file" | "zip" | "folder"
}

#[derive(Deserialize)]
struct RevealReq {
    path: String,
}

#[derive(Deserialize)]
struct DeleteReq {
    path: String,
}

#[derive(Deserialize)]
struct RemoveGDriveReq {
    account_id: String,
}

#[derive(Deserialize)]
struct MigrateRemoveGDriveReq {
    account_id: String,
    #[serde(default = "default_true")]
    migrate: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct CancelTaskReq {
    #[serde(default)]
    task_id: String,
}

#[derive(Deserialize)]
struct OpenUrlReq {
    url: String,
}

#[derive(Deserialize)]
struct SetMemberRoleReq {
    user_id: String,
    is_admin: bool,
}

#[derive(Deserialize)]
struct RemoveMemberReq {
    user_id: String,
}

#[derive(Deserialize)]
struct AccessSetReq {
    path: String,
    #[serde(default)]
    allowed_users: Vec<String>,
    #[serde(default)]
    password: String,
    #[serde(default)]
    clear_password: bool,
}

#[derive(Deserialize)]
struct AccessCheckReq {
    path: String,
}

#[derive(Deserialize)]
struct AccessUnlockReq {
    path: String,
    password: String,
}

#[derive(Deserialize)]
struct ClientLogReq {
    tag: Option<String>,
    message: String,
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

fn json_response(status: u16, body: &impl Serialize) -> Response<std::io::Cursor<Vec<u8>>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let header = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    Response::from_data(bytes)
        .with_status_code(StatusCode(status))
        .with_header(header)
}

fn err_response(status: u16, msg: impl Into<String>) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(status, &ErrorBody { error: msg.into() })
}

fn html_response(html: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
    Response::from_data(html.as_bytes().to_vec())
        .with_status_code(StatusCode(200))
        .with_header(header)
}

fn collect_folder_queue_entries(src: &Path, rel_prefix: &str) -> Vec<PendingFileEntry> {
    walkdir::WalkDir::new(src)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let rel = e
                .path()
                .strip_prefix(src)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            let full_rel = if rel_prefix.is_empty() {
                rel
            } else {
                format!("{rel_prefix}/{rel}")
            };
            let sz = e.metadata().map(|m| m.len()).unwrap_or(0);
            Some(PendingFileEntry {
                local_path: e.path().to_string_lossy().to_string(),
                rel_in_folder: full_rel,
                size_bytes: sz,
            })
        })
        .collect()
}

fn collect_file_queue_entries(paths: &[PathBuf], folder_path: &str) -> Vec<PendingFileEntry> {
    let sub = folder_path
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .split_once('/')
        .map(|(_, s)| s.trim_matches('/').to_string())
        .unwrap_or_default();
    paths
        .iter()
        .filter(|p| p.exists() && p.is_file())
        .filter_map(|p| {
            let fname = p.file_name()?.to_string_lossy().to_string();
            let rel = if sub.is_empty() {
                fname
            } else {
                format!("{sub}/{fname}")
            };
            let sz = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            Some(PendingFileEntry {
                local_path: p.to_string_lossy().to_string(),
                rel_in_folder: rel,
                size_bytes: sz,
            })
        })
        .collect()
}

fn parse_query_params(raw_url: &str) -> (String, HashMap<String, String>) {
    let full = format!("http://127.0.0.1{}", raw_url);
    match Url::parse(&full) {
        Ok(parsed) => {
            let path = parsed.path().to_string();
            let params: HashMap<String, String> = parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            (path, params)
        }
        Err(_) => (raw_url.to_string(), HashMap::new()),
    }
}

fn read_json_body<T: for<'de> Deserialize<'de>>(req: &mut Request) -> Result<T, String> {
    let mut body = String::new();
    req.as_reader()
        .read_to_string(&mut body)
        .map_err(|e| format!("Failed to read request body: {e}"))?;
    serde_json::from_str::<T>(&body).map_err(|e| format!("Invalid JSON body: {e}"))
}

fn get_auth_token(req: &Request) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("x-auth-token"))
        .map(|h| h.value.as_str().trim().to_string())
        .filter(|t| !t.is_empty())
}

struct ActiveAuth {
    token: String,
    user: PublicUser,
}

fn is_user_admin(state: &AppState, tok: &str) -> bool {
    match state.supabase {
        Some(ref sb) => sb
            .get_admin_storage_status(tok)
            .ok()
            .and_then(|v| v.get("is_admin").and_then(|x| x.as_bool()))
            .unwrap_or(false),
        None => true,
    }
}

fn sync_access_from_cloud(state: &AppState, tok: &str) {
    if let Some(ref sb) = state.supabase {
        if let Some(json_str) = sb.download_access_rules_json(tok) {
            state.access.load_from_json_str(&json_str);
        }
    }
}

fn err_access_denied(reason: &str, requires_password: bool) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(
        403,
        &json!({
            "error": reason,
            "requires_password": requires_password,
            "access_denied": true
        }),
    )
}

fn require_auth(state: &AppState, req: &Request) -> Result<ActiveAuth, String> {
    let token = get_auth_token(req).ok_or_else(|| "Unauthorized".to_string())?;
    if let Some(ref sb) = state.supabase {
        let sess = sb
            .get_session(&token)
            .ok_or_else(|| "Session expired. Please sign in again.".to_string())?;
        Ok(ActiveAuth {
            token: sess.access_token,
            user: sess.user,
        })
    } else {
        let user = state
            .auth
            .get_session(&token)
            .ok_or_else(|| "Session expired. Please sign in again.".to_string())?;
        Ok(ActiveAuth { token, user })
    }
}

fn backup_before_delete(
    state: &AppState,
    tok: &str,
    relative_path: &str,
    username: &str,
) -> Option<UndoAction> {
    let meta = match state.supabase {
        Some(ref sb) => sb.get_metadata(tok, relative_path).ok()?,
        None => get_metadata(&state.data_dir, relative_path).ok()?,
    };

    // Skip local undo backup for very large items (>20 MB or >25 files) so deletes start immediately & stay responsive
    if meta.size_bytes > 20 * 1024 * 1024 || meta.file_count > 25 {
        return None;
    }

    if meta.item_type == "file" {
        let dir = state.undo.alloc_backup_dir("file").ok()?;
        let dst = dir.join(&meta.name);
        let ok = match state.supabase {
            Some(ref sb) => sb
                .download_file_to(tok, relative_path, &dst, username, &ProgressTracker::new())
                .is_ok(),
            None => download_file_to(&state.data_dir, relative_path, &dst).is_ok(),
        };
        if ok {
            return Some(UndoAction::DeletedFile {
                folder: meta.parent_folder,
                name: meta.name,
                backup_path: dst,
            });
        }
    } else {
        let dir = state.undo.alloc_backup_dir("folder").ok()?;
        let ok = match state.supabase {
            Some(ref sb) => sb
                .download_folder_copy(tok, relative_path, &dir, username, &ProgressTracker::new())
                .is_ok(),
            None => download_folder_copy(&state.data_dir, relative_path, &dir).is_ok(),
        };
        if ok {
            return Some(UndoAction::DeletedFolder {
                name: meta.name.clone(),
                backup_dir: dir.join(&meta.name),
            });
        }
    }
    None
}

fn execute_inverse_action(
    state: &AppState,
    tok: &str,
    user: &PublicUser,
    action: UndoAction,
    is_redo: bool,
) -> Result<(String, Option<UndoAction>), String> {
    let verb = if is_redo { "Redo" } else { "Undo" };
    match action {
        UndoAction::CreatedFolder { name } => {
            let backup = backup_before_delete(state, tok, &name, &user.username);
            match state.supabase {
                Some(ref sb) => {
                    sb.delete_item(tok, &name, &user.username, &state.progress)?;
                }
                None => {
                    let res = delete_item(&state.data_dir, &name)?;
                    state
                        .metadata
                        .record_deleted(&res.relative_path, &res.item_type, &res.name, &user.username);
                }
            }
            let inverse = backup.or(Some(UndoAction::DeletedFolder {
                name: name.clone(),
                backup_dir: PathBuf::new(),
            }));
            Ok((format!("{verb}: Removed folder '{name}'."), inverse))
        }
        UndoAction::UploadedFolder { name } => {
            let backup = backup_before_delete(state, tok, &name, &user.username);
            match state.supabase {
                Some(ref sb) => {
                    sb.delete_item(tok, &name, &user.username, &state.progress)?;
                }
                None => {
                    let res = delete_item(&state.data_dir, &name)?;
                    state
                        .metadata
                        .record_deleted(&res.relative_path, &res.item_type, &res.name, &user.username);
                }
            }
            Ok((format!("{verb}: Removed uploaded folder '{name}'."), backup))
        }
        UndoAction::UploadedFiles { folder, names } => {
            let mut last_backup = None;
            let mut removed = 0usize;
            for name in &names {
                let rel = format!("{folder}/{name}");
                if last_backup.is_none() && names.len() == 1 {
                    last_backup = backup_before_delete(state, tok, &rel, &user.username);
                }
                let del = match state.supabase {
                    Some(ref sb) => sb.delete_item(tok, &rel, &user.username, &state.progress),
                    None => delete_item(&state.data_dir, &rel).map(|res| {
                        state.metadata.record_deleted(
                            &res.relative_path,
                            &res.item_type,
                            &res.name,
                            &user.username,
                        );
                        res
                    }),
                };
                if del.is_ok() {
                    removed += 1;
                }
            }
            Ok((
                format!("{verb}: Removed {removed} uploaded file(s) from '{folder}'."),
                last_backup,
            ))
        }
        UndoAction::DeletedFile {
            folder,
            name,
            backup_path,
        } => {
            if !backup_path.exists() {
                return Err(format!("Cannot restore '{name}': backup is no longer available."));
            }
            match state.supabase {
                Some(ref sb) => {
                    sb.upload_files_to_folder(
                        tok,
                        &folder,
                        &[backup_path.clone()],
                        &user.username,
                        &state.progress,
                    )?;
                }
                None => {
                    let res =
                        upload_files_to_folder(&state.data_dir, &folder, &[backup_path.clone()])?;
                    state
                        .metadata
                        .record_files_uploaded(&res.folder_name, &res.uploaded, &user.username);
                }
            }
            Ok((
                format!("{verb}: Restored file '{name}' into '{folder}'."),
                Some(UndoAction::UploadedFiles {
                    folder,
                    names: vec![name],
                }),
            ))
        }
        UndoAction::DeletedFolder { name, backup_dir } => {
            if backup_dir.as_os_str().is_empty() || !backup_dir.exists() {
                // Empty folder recreation
                match state.supabase {
                    Some(ref sb) => {
                        sb.create_folder(tok, &name, &user.username)?;
                    }
                    None => {
                        let f = create_folder(&state.data_dir, &name)?;
                        state
                            .metadata
                            .record_folder_created(&f.relative_path, &user.username);
                    }
                }
                return Ok((
                    format!("{verb}: Restored folder '{name}'."),
                    Some(UndoAction::CreatedFolder { name }),
                ));
            }
            match state.supabase {
                Some(ref sb) => {
                    sb.apply_folder_upload(
                        tok,
                        &backup_dir,
                        "create",
                        &user.username,
                        &state.progress,
                    )?;
                }
                None => {
                    let res = apply_folder_upload(&state.data_dir, &backup_dir, "create")?;
                    state.metadata.record_folder_uploaded(
                        &res.folder_name,
                        &res.copied_relative_paths,
                        &user.username,
                        &res.mode,
                    );
                }
            }
            Ok((
                format!("{verb}: Restored folder '{name}'."),
                Some(UndoAction::UploadedFolder { name }),
            ))
        }
    }
}

fn handle_request(state: &Arc<AppState>, mut req: Request) {
    let method = req.method().clone();
    let (path, params) = parse_query_params(req.url());

    // Serve UI
    if method == Method::Get && (path == "/" || path == "/index.html") {
        let _ = req.respond(html_response(INDEX_HTML));
        return;
    }

    // Public client diagnostic logging endpoint
    if method == Method::Post && path == "/api/log" {
        if let Ok(body) = read_json_body::<ClientLogReq>(&mut req) {
            let tag = body
                .tag
                .as_deref()
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .unwrap_or("UI");
            let msg: String = body.message.chars().take(2000).collect();
            logger::log(&format!("UI:{tag}"), &msg);
        }
        let _ = req.respond(json_response(200, &json!({ "ok": true })));
        return;
    }

    // Public app mode/config info
    if method == Method::Get && path == "/api/config" {
        let log_file = logger::log_path()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let resp = match state.supabase {
            Some(ref sb) => json_response(
                200,
                &json!({
                    "mode": "supabase",
                    "label": "Supabase Cloud",
                    "bucket": sb.config.bucket,
                    "min_password_length": 6,
                    "log_file": log_file
                }),
            ),
            None => json_response(
                200,
                &json!({
                    "mode": "local",
                    "label": "Local Mode",
                    "bucket": "",
                    "min_password_length": 4,
                    "log_file": log_file
                }),
            ),
        };
        let _ = req.respond(resp);
        return;
    }

    // Live operation progress polling endpoint (scoped per signed-in user account)
    if method == Method::Get && path == "/api/progress" {
        let user_opt = require_auth(state, &req).ok().map(|a| a.user);
        let (tasks, recent_tasks) = match user_opt {
            Some(ref u) => (
                state.tasks.active_snapshots_for_user(&u.id),
                state.tasks.recent_snapshots_for_user(&u.id),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let primary = tasks.first().cloned().unwrap_or_default();
        let _ = req.respond(json_response(
            200,
            &json!({
                "task_id": primary.task_id,
                "active": !tasks.is_empty(),
                "operation": primary.operation,
                "title": primary.title,
                "current_item": primary.current_item,
                "completed": primary.completed,
                "total": primary.total,
                "percent": primary.percent,
                "indeterminate": primary.indeterminate,
                "cancelling": primary.cancelling,
                "tasks": tasks,
                "recent_tasks": recent_tasks
            }),
        ));
        return;
    }

    if method == Method::Get && path == "/api/tasks" {
        let user_opt = require_auth(state, &req).ok().map(|a| a.user);
        let (tasks, recent_tasks) = match user_opt {
            Some(ref u) => (
                state.tasks.active_snapshots_for_user(&u.id),
                state.tasks.recent_snapshots_for_user(&u.id),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let _ = req.respond(json_response(
            200,
            &json!({ "tasks": tasks, "recent_tasks": recent_tasks }),
        ));
        return;
    }

    if method == Method::Post && path == "/api/tasks/recent/dismiss" {
        let uid = require_auth(state, &req)
            .ok()
            .map(|a| a.user.id)
            .unwrap_or_default();
        let tid = read_json_body::<CancelTaskReq>(&mut req)
            .map(|b| b.task_id)
            .unwrap_or_default();
        if !tid.trim().is_empty() {
            state.tasks.dismiss_recent_for_user(&uid, tid.trim());
        }
        let _ = req.respond(json_response(200, &json!({ "ok": true })));
        return;
    }

    if method == Method::Post && path == "/api/tasks/recent/clear" {
        let uid = require_auth(state, &req)
            .ok()
            .map(|a| a.user.id)
            .unwrap_or_default();
        state.tasks.clear_recent_for_user(&uid);
        let _ = req.respond(json_response(200, &json!({ "ok": true })));
        return;
    }

    // Cancel specific task (by task_id) or fallback to legacy single active operation
    if method == Method::Post && path == "/api/progress/cancel" {
        let tid = read_json_body::<CancelTaskReq>(&mut req)
            .map(|b| b.task_id)
            .unwrap_or_default();
        if !tid.trim().is_empty() {
            logger::log("CANCEL", &format!("User cancelled task_id={tid}"));
            let _ = state.tasks.cancel_task(tid.trim());
        } else {
            logger::log("CANCEL", "User clicked Cancel on progress bar");
            state.progress.request_cancel();
            state.tasks.cancel_all();
        }
        let _ = req.respond(json_response(200, &json!({ "ok": true })));
        return;
    }

    // Public auth endpoints
    if method == Method::Post && path == "/api/auth/signup" {
        let resp = match read_json_body::<SignUpReq>(&mut req) {
            Ok(body) => {
                let res = match state.supabase {
                    Some(ref sb) => sb.sign_up(&body.username, &body.email, &body.password),
                    None => state
                        .auth
                        .sign_up(&body.username, &body.email, &body.password),
                };
                match res {
                    Ok(auth_resp) => json_response(200, &auth_resp),
                    Err(e) => err_response(400, e),
                }
            }
            Err(e) => err_response(400, e),
        };
        let _ = req.respond(resp);
        return;
    }

    if method == Method::Post && path == "/api/auth/signin" {
        let resp = match read_json_body::<SignInReq>(&mut req) {
            Ok(body) => {
                let res = match state.supabase {
                    Some(ref sb) => sb.sign_in(&body.identifier, &body.password),
                    None => state.auth.sign_in(&body.identifier, &body.password),
                };
                match res {
                    Ok(auth_resp) => json_response(200, &auth_resp),
                    Err(e) => err_response(401, e),
                }
            }
            Err(e) => err_response(400, e),
        };
        let _ = req.respond(resp);
        return;
    }

    if method == Method::Post && path == "/api/auth/signout" {
        if let Some(token) = get_auth_token(&req) {
            if let Ok(active) = require_auth(state, &req) {
                let paused = state.tasks.pause_user(&active.user.id);
                if paused > 0 {
                    logger::log(
                        "AUTH",
                        &format!(
                            "Paused {paused} running task(s) on sign out for user_id={}",
                            active.user.id
                        ),
                    );
                }
            }
            if let Some(ref sb) = state.supabase {
                sb.sign_out(&token);
            } else {
                state.auth.sign_out(&token);
            }
        }
        let _ = req.respond(json_response(200, &json!({ "ok": true })));
        return;
    }

    if method == Method::Post && path == "/api/auth/forgot-password" {
        let resp = match read_json_body::<ForgotPasswordReq>(&mut req) {
            Ok(body) => match state.supabase {
                Some(ref sb) => match sb.request_password_reset(&body.identifier) {
                    Ok((email, message)) => {
                        json_response(200, &json!({ "ok": true, "email": email, "message": message }))
                    }
                    Err(e) => err_response(400, e),
                },
                None => err_response(
                    400,
                    "Password reset via email is only available in Cloud (Supabase) mode.",
                ),
            },
            Err(e) => err_response(400, e),
        };
        let _ = req.respond(resp);
        return;
    }

    if method == Method::Post && path == "/api/auth/reset-password" {
        let resp = match read_json_body::<ResetPasswordReq>(&mut req) {
            Ok(body) => match state.supabase {
                Some(ref sb) => match sb.complete_password_reset(
                    &body.identifier,
                    &body.recovery_input,
                    &body.new_password,
                ) {
                    Ok(message) => json_response(200, &json!({ "ok": true, "message": message })),
                    Err(e) => err_response(400, e),
                },
                None => err_response(
                    400,
                    "Password reset via email is only available in Cloud (Supabase) mode.",
                ),
            },
            Err(e) => err_response(400, e),
        };
        let _ = req.respond(resp);
        return;
    }

    if method == Method::Post && path == "/api/auth/resend-confirmation" {
        let resp = match read_json_body::<ForgotPasswordReq>(&mut req) {
            Ok(body) => match state.supabase {
                Some(ref sb) => match sb.resend_confirmation(&body.identifier) {
                    Ok(message) => json_response(200, &json!({ "ok": true, "message": message })),
                    Err(e) => err_response(400, e),
                },
                None => err_response(
                    400,
                    "Email confirmation is only available in Cloud (Supabase) mode.",
                ),
            },
            Err(e) => err_response(400, e),
        };
        let _ = req.respond(resp);
        return;
    }

    // Protected endpoints
    let active = match require_auth(state, &req) {
        Ok(a) => a,
        Err(msg) => {
            let _ = req.respond(err_response(401, msg));
            return;
        }
    };
    let user = active.user;
    let tok = active.token;

    let resp = match (method, path.as_str()) {
        (Method::Get, "/api/auth/me") => json_response(
            200,
            &json!({
                "user": user,
                "mode": if state.supabase.is_some() { "supabase" } else { "local" },
                "data_dir": state.data_dir.to_string_lossy()
            }),
        ),

        (Method::Get, "/api/storage/usage") => {
            let res = match state.supabase {
                Some(ref sb) => sb.get_storage_usage(&tok),
                None => {
                    let limit_gb: f64 = std::env::var("STORAGE_LIMIT_GB")
                        .ok()
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|v| *v > 0.0 && v.is_finite())
                        .unwrap_or(1.0);
                    let limit_bytes = (limit_gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
                    get_local_storage_usage(&state.data_dir, limit_bytes)
                }
            };
            match res {
                Ok(usage) => json_response(200, &usage),
                Err(e) => err_response(500, e),
            }
        }

        (Method::Get, "/api/folders") => {
            let res = match state.supabase {
                Some(ref sb) => sb.list_root_folders(&tok),
                None => list_root_folders(&state.data_dir).map(|mut folders| {
                    enrich_folders_with_audit(&mut folders, &state.metadata);
                    folders
                }),
            };
            match res {
                Ok(folders) => json_response(200, &json!({ "folders": folders })),
                Err(e) => err_response(500, e),
            }
        }

        (Method::Post, "/api/folders") => match read_json_body::<CreateFolderReq>(&mut req) {
            Ok(body) => {
                let parent = body.parent_path.trim().replace('\\', "/");
                let parent = parent.trim_matches('/').to_string();
                let res = match state.supabase {
                    Some(ref sb) => sb.create_folder_at(&tok, &parent, &body.name, &user.username),
                    None => create_folder_at(&state.data_dir, &parent, &body.name).map(|mut folder| {
                        state
                            .metadata
                            .record_folder_created(&folder.relative_path, &user.username);
                        let mut list = vec![folder];
                        enrich_folders_with_audit(&mut list, &state.metadata);
                        folder = list.remove(0);
                        folder
                    }),
                };
                match res {
                    Ok(folder) => {
                        if parent.is_empty() {
                            state.undo.push_undo(
                                &user.id,
                                UndoAction::CreatedFolder {
                                    name: folder.name.clone(),
                                },
                            );
                        }
                        json_response(201, &json!({ "folder": folder }))
                    }
                    Err(e) => err_response(400, e),
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Get, "/api/access/summary") => {
            sync_access_from_cloud(state, &tok);
            let is_admin = is_user_admin(state, &tok);
            let is_sa = crate::access_control::is_super_admin(&user.username, &user.email);
            let summary = state.access.all_summary();
            json_response(
                200,
                &json!({
                    "is_admin": is_admin || is_sa,
                    "is_super_admin": is_sa,
                    "rules": summary
                }),
            )
        }

        (Method::Get, "/api/access/info") => {
            sync_access_from_cloud(state, &tok);
            let rel = params.get("path").cloned().unwrap_or_default();
            let is_admin = is_user_admin(state, &tok);
            let is_sa = crate::access_control::is_super_admin(&user.username, &user.email);
            let info = state
                .access
                .get_info(&rel, &user.id, &user.username, &user.email, is_admin);
            json_response(
                200,
                &json!({ "info": info, "is_admin": is_admin || is_sa, "is_super_admin": is_sa }),
            )
        }

        (Method::Post, "/api/access/set") => match read_json_body::<AccessSetReq>(&mut req) {
            Ok(body) => {
                sync_access_from_cloud(state, &tok);
                let is_admin = is_user_admin(state, &tok);
                if let Err(msg) = state
                    .access
                    .can_user_manage(&body.path, &user.username, &user.email, is_admin)
                {
                    err_response(403, msg)
                } else {
                    let pw = if body.password.trim().is_empty() {
                        None
                    } else {
                        Some(body.password)
                    };
                    state.access.set_rule(
                        &body.path,
                        body.allowed_users,
                        pw,
                        body.clear_password,
                        &user.username,
                        &user.email,
                    );
                    if let Some(ref sb) = state.supabase {
                        let bytes = state.access.export_json_bytes();
                        if let Err(e) = sb.upload_access_rules_json(&tok, &bytes) {
                            logger::log("ACCESS", &format!("Cloud sync access_rules warning: {e}"));
                        }
                    }
                    let info = state.access.get_info(
                        &body.path,
                        &user.id,
                        &user.username,
                        &user.email,
                        true,
                    );
                    json_response(
                        200,
                        &json!({
                            "ok": true,
                            "info": info,
                            "message": "Access permissions updated successfully."
                        }),
                    )
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Post, "/api/access/reveal-password") => {
            match read_json_body::<AccessCheckReq>(&mut req) {
                Ok(body) => {
                    sync_access_from_cloud(state, &tok);
                    match state
                        .access
                        .reveal_password(&body.path, &user.username, &user.email)
                    {
                        Ok(password) => json_response(200, &json!({ "ok": true, "password": password })),
                        Err(e) => err_response(403, e),
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/access/check") => match read_json_body::<AccessCheckReq>(&mut req) {
            Ok(body) => {
                sync_access_from_cloud(state, &tok);
                let is_admin = is_user_admin(state, &tok);
                let chk = state.access.check_access(
                    &body.path,
                    &user.id,
                    &user.username,
                    &user.email,
                    is_admin,
                );
                json_response(200, &chk)
            }
            Err(e) => err_response(400, e),
        },

        (Method::Post, "/api/access/unlock") => match read_json_body::<AccessUnlockReq>(&mut req) {
            Ok(body) => {
                sync_access_from_cloud(state, &tok);
                match state
                    .access
                    .unlock_with_password(&body.path, &user.id, &body.password)
                {
                    Ok(_) => json_response(200, &json!({ "ok": true })),
                    Err(e) => err_response(403, e),
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Get, "/api/folder-files") => {
            let folder_rel = params.get("path").cloned().unwrap_or_default();
            if !folder_rel.trim().is_empty() {
                sync_access_from_cloud(state, &tok);
                let is_admin = is_user_admin(state, &tok);
                let chk = state.access.check_access(
                    &folder_rel,
                    &user.id,
                    &user.username,
                    &user.email,
                    is_admin,
                );
                if !chk.allowed {
                    let _ = req.respond(err_access_denied(&chk.reason, chk.requires_password));
                    return;
                }
            }
            let res = match state.supabase {
                Some(ref sb) => sb.list_folder_contents(&tok, &folder_rel),
                None => list_folder_contents(&state.data_dir, &folder_rel).map(|mut contents| {
                    enrich_folders_with_audit(&mut contents.subfolders, &state.metadata);
                    enrich_files_with_audit(&mut contents.files, &state.metadata);
                    contents
                }),
            };
            match res {
                Ok(contents) => json_response(
                    200,
                    &json!({
                        "folder": contents.folder,
                        "subfolders": contents.subfolders,
                        "files": contents.files
                    }),
                ),
                Err(e) => err_response(404, e),
            }
        }

        (Method::Get, "/api/metadata") => {
            let rel = params.get("path").cloned().unwrap_or_default();
            if !rel.trim().is_empty() {
                sync_access_from_cloud(state, &tok);
                let is_admin = is_user_admin(state, &tok);
                let chk = state.access.check_access(
                    &rel,
                    &user.id,
                    &user.username,
                    &user.email,
                    is_admin,
                );
                if !chk.allowed {
                    let _ = req.respond(err_access_denied(&chk.reason, chk.requires_password));
                    return;
                }
            }
            let res = match state.supabase {
                Some(ref sb) => sb.get_metadata(&tok, &rel),
                None => get_metadata(&state.data_dir, &rel).map(|mut meta| {
                    enrich_metadata_with_audit(&mut meta, &state.metadata);
                    meta
                }),
            };
            match res {
                Ok(meta) => json_response(200, &meta),
                Err(e) => err_response(404, e),
            }
        }

        (Method::Get, "/api/search/suggest") => {
            let q = params.get("q").cloned().unwrap_or_default();
            let limit = params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(10)
                .clamp(1, 30);
            let res = match state.supabase {
                Some(ref sb) => sb.suggest_items(&tok, &q, limit),
                None => Ok(suggest_items(&state.data_dir, &q, limit)),
            };
            match res {
                Ok(suggestions) => json_response(200, &json!({ "suggestions": suggestions })),
                Err(e) => err_response(500, e),
            }
        }

        (Method::Get, "/api/search/recent") => {
            let res = match state.supabase {
                Some(ref sb) => sb.get_recent_searches(&tok, &user.id, 10),
                None => Ok(state.history.get_recent(&user.id, 10)),
            };
            match res {
                Ok(recent) => json_response(200, &json!({ "recent": recent })),
                Err(e) => err_response(500, e),
            }
        }

        (Method::Post, "/api/search/recent") => match read_json_body::<RecordRecentReq>(&mut req) {
            Ok(body) => {
                let res = match state.supabase {
                    Some(ref sb) => sb.record_recent_search(
                        &tok,
                        &user.id,
                        &body.query,
                        body.item_type,
                        body.relative_path,
                    ),
                    None => state.history.record(
                        &user.id,
                        &body.query,
                        body.item_type,
                        body.relative_path,
                    ),
                };
                match res {
                    Ok(recent) => json_response(200, &json!({ "recent": recent })),
                    Err(e) => err_response(500, e),
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Delete, "/api/search/recent") => {
            if let Some(q) = params.get("q") {
                let res = match state.supabase {
                    Some(ref sb) => sb.remove_recent_search(&tok, &user.id, q),
                    None => state.history.remove(&user.id, q),
                };
                match res {
                    Ok(recent) => json_response(200, &json!({ "recent": recent })),
                    Err(e) => err_response(500, e),
                }
            } else {
                let res = match state.supabase {
                    Some(ref sb) => sb.clear_recent_searches(&tok, &user.id),
                    None => state.history.clear(&user.id),
                };
                match res {
                    Ok(()) => json_response(200, &json!({ "recent": Value::Array(vec![]) })),
                    Err(e) => err_response(500, e),
                }
            }
        }

        (Method::Post, "/api/upload/folder/pick-and-inspect") => {
            logger::log("UPLOAD", "pick-and-inspect: opening native folder picker (local + MTP)");
            let t0 = std::time::Instant::now();
            let picked = win_shell::pick_folder_any("Select Folder to Upload", &state.progress);
            let elapsed_ms = t0.elapsed().as_millis();
            match picked {
                Err(e) if e == CANCELLED_ERR => {
                    logger::log("CANCEL", "pick-and-inspect cancelled during device staging");
                    json_response(
                        200,
                        &json!({ "cancelled": true, "message": "Operation cancelled and temporary files removed." }),
                    )
                }
                Err(e) => {
                    logger::log("UPLOAD", &format!("pick-and-inspect: picker ERROR {e}"));
                    err_response(400, e)
                }
                Ok(None) => {
                    logger::log(
                        "UPLOAD",
                        &format!("pick-and-inspect: picker returned None after {elapsed_ms}ms"),
                    );
                    json_response(200, &json!({ "cancelled": true }))
                }
                Ok(Some(picked_folder)) => {
                    let folder_path = picked_folder.path().to_path_buf();
                    logger::log(
                        "UPLOAD",
                        &format!(
                            "pick-and-inspect: picked '{}' after {elapsed_ms}ms",
                            folder_path.display()
                        ),
                    );
                    let fname = folder_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "folder".into());
                    let _pg = ProgressGuard::start(
                        &state.progress,
                        "inspect",
                        format!("Checking folder '{}'...", fname),
                        0,
                    );
                    let res = match state.supabase {
                        Some(ref sb) => sb.inspect_folder_upload(&tok, &folder_path, &state.progress),
                        None => inspect_folder_upload(&state.data_dir, &folder_path),
                    };
                    match res {
                        Ok(inspection) => {
                            if inspection.status == "exact_duplicate" {
                                win_shell::cleanup_if_mtp_temp(&folder_path);
                            }
                            logger::log(
                                "UPLOAD",
                                &format!(
                                    "pick-and-inspect: ok status={} folder='{}' files={}",
                                    inspection.status,
                                    inspection.folder_name,
                                    inspection.total_source_files
                                ),
                            );
                            json_response(
                                200,
                                &json!({ "cancelled": false, "inspection": inspection }),
                            )
                        }
                        Err(e) if e == CANCELLED_ERR => {
                            win_shell::cleanup_if_mtp_temp(&folder_path);
                            json_response(
                                200,
                                &json!({ "cancelled": true, "message": "Folder check cancelled." }),
                            )
                        }
                        Err(e) => {
                            win_shell::cleanup_if_mtp_temp(&folder_path);
                            logger::log("UPLOAD", &format!("pick-and-inspect: ERROR {e}"));
                            err_response(400, e)
                        }
                    }
                }
            }
        }

        (Method::Post, "/api/upload/folder/inspect-path") => {
            match read_json_body::<InspectFolderPathReq>(&mut req) {
                Ok(body) => {
                    let folder_path = if win_shell::is_mtp_token(&body.source_path) {
                        logger::log("MTP", &format!("inspect-path: staging '{}'", body.source_path));
                        match win_shell::stage_pending_token(&body.source_path, &state.progress) {
                            Ok(pf) => pf.path().to_path_buf(),
                            Err(e) if e == CANCELLED_ERR => {
                                logger::log("CANCEL", "inspect-path cancelled during device staging");
                                let _ = req.respond(json_response(
                                    200,
                                    &json!({ "cancelled": true, "message": "Device copy cancelled." }),
                                ));
                                return;
                            }
                            Err(e) => {
                                logger::log("MTP", &format!("inspect-path staging ERROR: {e}"));
                                let _ = req.respond(err_response(400, e));
                                return;
                            }
                        }
                    } else {
                        PathBuf::from(&body.source_path)
                    };
                    logger::log(
                        "UPLOAD",
                        &format!("inspect-path: '{}'", folder_path.display()),
                    );
                    let fname = folder_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "folder".into());
                    let _pg = ProgressGuard::start(
                        &state.progress,
                        "inspect",
                        format!("Checking folder '{}'...", fname),
                        0,
                    );
                    let res = match state.supabase {
                        Some(ref sb) => sb.inspect_folder_upload(&tok, &folder_path, &state.progress),
                        None => inspect_folder_upload(&state.data_dir, &folder_path),
                    };
                    match res {
                        Ok(inspection) => {
                            if inspection.status == "exact_duplicate" {
                                win_shell::cleanup_if_mtp_temp(&folder_path);
                            }
                            logger::log(
                                "UPLOAD",
                                &format!(
                                    "inspect-path: ok status={} folder='{}' files={}",
                                    inspection.status,
                                    inspection.folder_name,
                                    inspection.total_source_files
                                ),
                            );
                            json_response(200, &json!({ "inspection": inspection }))
                        }
                        Err(e) => {
                            win_shell::cleanup_if_mtp_temp(&folder_path);
                            logger::log("UPLOAD", &format!("inspect-path: ERROR {e}"));
                            err_response(400, e)
                        }
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Get, "/api/upload/queue") => match state.upload_queue.load_for_user(&user.id) {
            None => json_response(200, &json!({ "has_pending": false })),
            Some(job) => {
                let remaining = job.remaining_files().len();
                let cloud_state = state
                    .supabase
                    .as_ref()
                    .map(|sb| sb.get_cloud_folder_state(&tok, &job.target_folder));
                json_response(
                    200,
                    &json!({
                        "has_pending": true,
                        "id": job.id,
                        "kind": job.kind,
                        "target_folder": job.target_folder,
                        "total_files": job.files.len(),
                        "completed_count": job.completed_rels.len(),
                        "remaining_count": remaining,
                        "created_at": job.created_at,
                        "cloud_state": cloud_state
                    }),
                )
            }
        },

        (Method::Post, "/api/upload/queue/resume") => match state.upload_queue.load_for_user(&user.id) {
            None => json_response(200, &json!({ "cancelled": true, "message": "No pending upload found." })),
            Some(job) => match state.supabase {
                Some(ref sb) => {
                    let task = state.tasks.spawn_task(
                        "upload",
                        format!("Resuming '{}'...", job.target_folder),
                        job.files.len(),
                    );
                    let _tg = OwnedTaskGuard::new(task.clone());
                    match sb.resume_upload_job(
                        &tok,
                        &job,
                        &state.upload_queue,
                        &user.username,
                        &task,
                    ) {
                        Ok(result) => {
                            state.upload_queue.clear_for_user(&user.id);
                            json_response(200, &result)
                        }
                        Err(e) if e == CANCELLED_ERR => json_response(
                            200,
                            &json!({ "cancelled": true, "message": "Resumed upload cancelled & rolled back." }),
                        ),
                        Err(e) => err_response(400, e),
                    }
                }
                None => {
                    state.upload_queue.clear_for_user(&user.id);
                    json_response(
                        200,
                        &json!({ "cancelled": true, "message": "Queue cleared (local mode)." }),
                    )
                }
            },
        },

        (Method::Get, "/api/delete/queue") => match state.upload_queue.load_delete_for_user(&user.username) {
            None => json_response(200, &json!({ "has_pending": false })),
            Some(job) => {
                let cloud_state = state
                    .supabase
                    .as_ref()
                    .map(|sb| sb.get_cloud_folder_state(&tok, &job.target_path));
                json_response(
                    200,
                    &json!({
                        "has_pending": true,
                        "id": job.id,
                        "target_path": job.target_path,
                        "total_files": job.total_files,
                        "snapshot_count": job.snapshot_file_ids.len(),
                        "trashed_count": job.trashed_items.len(),
                        "phase": job.phase,
                        "created_at": job.created_at,
                        "cloud_state": cloud_state
                    }),
                )
            }
        },

        (Method::Post, "/api/delete/queue/resume") => match state.upload_queue.load_delete_for_user(&user.username) {
            None => json_response(200, &json!({ "cancelled": true, "message": "No interrupted delete found." })),
            Some(job) => match state.supabase {
                Some(ref sb) => {
                    let task = state.tasks.spawn_task(
                        "delete",
                        format!("Resuming delete '{}'...", job.target_path),
                        job.snapshot_file_ids.len().max(1),
                    );
                    let _tg = OwnedTaskGuard::new(task.clone());
                    match sb.delete_item_tracked_with_snapshot(
                        &tok,
                        &job.target_path,
                        &user.username,
                        &task,
                        Some(&state.upload_queue),
                        Some(&job.snapshot_file_ids),
                    ) {
                        Ok(res) => {
                            state.upload_queue.clear_delete_for_user(&user.username);
                            json_response(200, &res)
                        }
                        Err(e) if e == CANCELLED_ERR => {
                            state.upload_queue.clear_delete_for_user(&user.username);
                            json_response(
                                200,
                                &json!({ "cancelled": true, "message": "Delete cancelled and files restored." }),
                            )
                        }
                        Err(e) => {
                            state.upload_queue.clear_delete_for_user(&user.username);
                            err_response(400, e)
                        }
                    }
                }
                None => {
                    state.upload_queue.clear_delete_for_user(&user.username);
                    json_response(200, &json!({ "cancelled": true, "message": "Delete queue cleared." }))
                }
            },
        },

        (Method::Post, "/api/delete/queue/restore") => match state.upload_queue.load_delete_for_user(&user.username) {
            None => json_response(200, &json!({ "ok": true, "message": "No interrupted delete found." })),
            Some(job) => match state.supabase {
                Some(ref sb) => {
                    let task = state.tasks.spawn_task(
                        "delete",
                        format!("Restoring '{}' from Trash...", job.target_path),
                        job.trashed_items.len().max(1),
                    );
                    let _tg = OwnedTaskGuard::new(task.clone());
                    match sb.restore_deleted_job(
                        &tok,
                        &job,
                        &state.upload_queue,
                        &task,
                    ) {
                        Ok(msg) => {
                            state.upload_queue.clear_delete_for_user(&user.username);
                            json_response(200, &json!({ "ok": true, "message": msg }))
                        }
                        Err(e) => err_response(400, e),
                    }
                }
                None => {
                    state.upload_queue.clear_delete_for_user(&user.username);
                    json_response(200, &json!({ "ok": true, "message": "Delete queue cleared." }))
                }
            },
        },

        (Method::Post, "/api/upload/queue/discard") => {
            // Safe Discard: even for brand-new folder uploads, remove ONLY files belonging
            // to this upload job; keep any files added by friends while offline!
            if let Some(job) = state.upload_queue.load_for_user(&user.id) {
                if let Some(ref sb) = state.supabase {
                    if !job.completed_rels.is_empty() && job.kind == "folder_root" {
                        let task = state.tasks.spawn_task(
                            "delete",
                            format!("Cleaning up '{}'...", job.target_folder),
                            job.completed_rels.len(),
                        );
                        let _tg = OwnedTaskGuard::new(task.clone());
                        if let Ok(contents) = sb.list_folder_contents(&tok, &job.target_folder) {
                            let uploaded_set: std::collections::HashSet<String> = job
                                .files
                                .iter()
                                .map(|f| f.rel_in_folder.replace('\\', "/").to_lowercase())
                                .collect();
                            let has_friend_files = contents.files.iter().any(|cf| {
                                let rel = cf
                                    .relative_path
                                    .split_once('/')
                                    .map(|(_, r)| r)
                                    .unwrap_or(&cf.name)
                                    .replace('\\', "/")
                                    .to_lowercase();
                                !uploaded_set.contains(&rel)
                            });
                            if has_friend_files {
                                for rel in &job.completed_rels {
                                    let p = format!("{}/{}", job.target_folder, rel);
                                    let _ = sb.delete_item(&tok, &p, &user.username, &task);
                                }
                            } else {
                                let _ = sb.delete_item(&tok, &job.target_folder, &user.username, &task);
                            }
                        }
                    }
                }
                if !job.source_folder.trim().is_empty() {
                    win_shell::cleanup_if_mtp_temp(Path::new(&job.source_folder));
                }
            }
            state.upload_queue.clear_for_user(&user.id);
            json_response(
                200,
                &json!({ "ok": true, "message": "Pending upload cancelled and cleaned up (teammate files preserved)." }),
            )
        }

        (Method::Get, "/api/migration/queue") => match state.upload_queue.load_migration_for_user(&user.id) {
            None => json_response(200, &json!({ "has_pending": false })),
            Some(job) => json_response(
                200,
                &json!({
                    "has_pending": true,
                    "id": job.id,
                    "source_account_id": job.source_account_id,
                    "source_label": job.source_label,
                    "total_files": job.files.len(),
                    "remaining_count": job.remaining_count(),
                    "created_at": job.created_at
                }),
            ),
        },

        (Method::Post, "/api/migration/queue/resume") => match state.upload_queue.load_migration_for_user(&user.id) {
            None => json_response(200, &json!({ "cancelled": true, "message": "No pending migration found." })),
            Some(job) => match state.supabase {
                Some(ref _sb) => {
                    state.tasks.clear_paused_for_user(&user.id, "migrate");
                    let task = state.tasks.spawn_task_for_user(
                        &user.id,
                        "migrate",
                        format!("Resuming migration of {}...", job.source_label),
                        job.files.len(),
                    );
                    let tid = task.task_id().to_string();
                    let st_bg = Arc::clone(state);
                    let tok_bg = tok.clone();
                    let uid_bg = user.id.clone();
                    let label_bg = job.source_label.clone();
                    let label_resp = label_bg.clone();
                    std::thread::spawn(move || {
                        let Some(ref sb_bg) = st_bg.supabase else {
                            task.finish_with_outcome("failed", "Cloud backend unavailable.");
                            return;
                        };
                        match sb_bg.execute_migration_job(&tok_bg, &job, &uid_bg, &st_bg.upload_queue, &task) {
                            Ok(v) => {
                                let msg = v
                                    .get("message")
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("Migration completed.")
                                    .to_string();
                                task.finish_with_outcome("completed", &msg);
                                sb_bg.append_notification(
                                    &tok_bg,
                                    &uid_bg,
                                    "completed",
                                    &format!("Migrated {label_bg}"),
                                    &msg,
                                );
                            }
                            Err(e) if e == CANCELLED_ERR => {
                                let msg = "Migration paused — source Drive stays connected.";
                                task.finish_with_outcome("cancelled", msg);
                                sb_bg.append_notification(
                                    &tok_bg,
                                    &uid_bg,
                                    "cancelled",
                                    &format!("Paused {label_bg} migration"),
                                    msg,
                                );
                            }
                            Err(e) => {
                                logger::log("MIGRATE", &format!("Resume migration error: {e}"));
                                task.finish_with_outcome("failed", &e);
                                sb_bg.append_notification(
                                    &tok_bg,
                                    &uid_bg,
                                    "failed",
                                    &format!("Migration failed: {label_bg}"),
                                    &e,
                                );
                            }
                        }
                    });
                    json_response(
                        202,
                        &json!({
                            "ok": true,
                            "accepted": true,
                            "task_id": tid,
                            "message": format!("Resuming migration of {label_resp} in the background...")
                        }),
                    )
                }
                None => err_response(400, "Migration is only available in Cloud mode."),
            },
        },

        (Method::Post, "/api/migration/queue/discard") => {
            state.upload_queue.clear_migration_for_user(&user.id);
            json_response(
                200,
                &json!({ "ok": true, "message": "Migration cancelled. Source Google Drive remains connected with all remaining files intact." }),
            )
        }

        (Method::Get, "/api/download/queue") => match state.upload_queue.load_download_for_user(&user.id) {
            None => json_response(200, &json!({ "has_pending": false })),
            Some(job) => json_response(
                200,
                &json!({
                    "has_pending": true,
                    "id": job.id,
                    "kind": job.kind,
                    "source_path": job.source_path,
                    "destination_path": job.destination_path,
                    "total_files": job.files.len(),
                    "remaining_count": job.remaining_count(),
                    "created_at": job.created_at
                }),
            ),
        },

        (Method::Post, "/api/download/queue/discard") => {
            if let Some(job) = state.upload_queue.load_download_for_user(&user.id) {
                if job.kind == "zip" || job.kind == "file" {
                    let p = PathBuf::from(&job.destination_path);
                    let _ = std::fs::remove_file(p.with_extension("part"));
                }
            }
            state.upload_queue.clear_download_for_user(&user.id);
            json_response(200, &json!({ "ok": true, "message": "Pending download cleared." }))
        }

        (Method::Post, "/api/upload/folder/apply") => {
            match read_json_body::<ApplyFolderUploadReq>(&mut req) {
                Ok(body) => {
                    let src = PathBuf::from(&body.source_path);
                    logger::log(
                        "UPLOAD",
                        &format!("folder/apply: mode={} src='{}'", body.mode, src.display()),
                    );
                    let folder_name = src
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "folder".into());
                    // Save pending upload queue for ALL folder modes (create / replace / merge / add_new)
                    let job_kind = match body.mode.as_str() {
                        "replace" => "folder_replace",
                        "merge" => "folder_merge",
                        "add_new" => "folder_add_new",
                        _ => "folder_root",
                    };
                    let entries = collect_folder_queue_entries(&src, "");
                    let total_entries = entries.len();
                    let q_job_id = if !entries.is_empty() {
                        Some(
                            state
                                .upload_queue
                                .save_new_for_user(&user.id, job_kind, &folder_name, &src.to_string_lossy(), entries)
                                .id,
                        )
                    } else {
                        None
                    };
                    let q_ctx = q_job_id.as_deref().map(|id| (&state.upload_queue, id));
                    let task = state.tasks.spawn_task(
                        "upload",
                        format!("Uploading folder '{}'...", folder_name),
                        total_entries,
                    );
                    let _tg = OwnedTaskGuard::new(task.clone());
                    let res = match state.supabase {
                        Some(ref sb) => sb.apply_folder_upload_with_queue(
                            &tok,
                            &src,
                            &body.mode,
                            &user.username,
                            &task,
                            q_ctx,
                        ),
                        None => {
                            let _pg = ProgressGuard::start(
                                &state.progress,
                                "upload",
                                format!("Uploading folder '{}'...", folder_name),
                                0,
                            );
                            apply_folder_upload(&state.data_dir, &src, &body.mode).map(|result| {
                                state.metadata.record_folder_uploaded(
                                    &result.folder_name,
                                    &result.copied_relative_paths,
                                    &user.username,
                                    &result.mode,
                                );
                                result
                            })
                        }
                    };
                    // Queue is complete (or cancelled & rolled back)
                    state.upload_queue.clear_for_user(&user.id);
                    // Always remove staged MTP temp folder after upload completes or fails
                    win_shell::cleanup_if_mtp_temp(&src);
                    match res {
                        Ok(result) => {
                            logger::log(
                                "UPLOAD",
                                &format!(
                                    "folder/apply: ok folder='{}' mode={} copied_files={} msg={}",
                                    result.folder_name,
                                    result.mode,
                                    result.copied_files,
                                    result.message
                                ),
                            );
                            if result.mode == "create" {
                                state.undo.push_undo(
                                    &user.id,
                                    UndoAction::UploadedFolder {
                                        name: result.folder_name.clone(),
                                    },
                                );
                            }
                            json_response(200, &result)
                        }
                        Err(e) if e == CANCELLED_ERR => {
                            logger::log("CANCEL", "folder/apply cancelled and rolled back");
                            json_response(
                                200,
                                &json!({ "cancelled": true, "message": "Upload cancelled — all uploaded items were removed." }),
                            )
                        }
                        Err(e) => {
                            logger::log("UPLOAD", &format!("folder/apply: ERROR {e}"));
                            err_response(400, e)
                        }
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/upload/folder/pick-into-parent") => {
            match read_json_body::<PickFolderIntoParentReq>(&mut req) {
                Ok(body) => {
                    let parent = body.parent_path.trim().replace('\\', "/");
                    let parent = parent.trim_matches('/').to_string();
                    match win_shell::pick_folder_any("Select Subfolder to Upload", &state.progress) {
                        Err(e) if e == CANCELLED_ERR => json_response(
                            200,
                            &json!({ "cancelled": true, "message": "Operation cancelled." }),
                        ),
                        Err(e) => err_response(400, e),
                        Ok(None) => json_response(200, &json!({ "cancelled": true })),
                        Ok(Some(picked_folder)) => {
                            let src = picked_folder.path().to_path_buf();
                            let sub_name = src
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "folder".into());
                            let rel_prefix = {
                                let p_sub = parent
                                    .split_once('/')
                                    .map(|(_, s)| s.trim_matches('/').to_string())
                                    .unwrap_or_default();
                                if p_sub.is_empty() {
                                    sub_name.clone()
                                } else {
                                    format!("{p_sub}/{sub_name}")
                                }
                            };
                            let entries = collect_folder_queue_entries(&src, &rel_prefix);
                            let total_entries = entries.len();
                            let q_job_id = if !entries.is_empty() {
                                Some(
                                    state
                                        .upload_queue
                                        .save_new_for_user(&user.id, "folder_nested", &parent, &src.to_string_lossy(), entries)
                                        .id,
                                )
                            } else {
                                None
                            };
                            let q_ctx = q_job_id.as_deref().map(|id| (&state.upload_queue, id));
                            let task = state.tasks.spawn_task(
                                "upload",
                                format!("Uploading subfolder '{}'...", sub_name),
                                total_entries,
                            );
                            let _tg = OwnedTaskGuard::new(task.clone());
                            let res = match state.supabase {
                                Some(ref sb) => sb.upload_folder_into_parent_with_queue(
                                    &tok,
                                    &parent,
                                    &src,
                                    &user.username,
                                    &task,
                                    q_ctx,
                                ),
                                None => {
                                    let _pg = ProgressGuard::start(
                                        &state.progress,
                                        "upload",
                                        format!("Uploading folder '{}' into '{}'...", sub_name, parent),
                                        0,
                                    );
                                    let dst_parent = crate::storage::resolve_safe_path(&state.data_dir, &parent)
                                        .unwrap_or_else(|_| state.data_dir.join(&parent));
                                    apply_folder_upload(&dst_parent, &src, "create")
                                }
                            };
                            state.upload_queue.clear_for_user(&user.id);
                            win_shell::cleanup_if_mtp_temp(&src);
                            match res {
                                Ok(result) => json_response(200, &result),
                                Err(e) if e == CANCELLED_ERR => json_response(
                                    200,
                                    &json!({ "cancelled": true, "message": "Upload cancelled — all uploaded items were removed." }),
                                ),
                                Err(e) => err_response(400, e),
                            }
                        }
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/upload/folder/upload-into-parent") => {
            match read_json_body::<UploadFolderIntoParentReq>(&mut req) {
                Ok(body) => {
                    let parent = body.parent_path.trim().replace('\\', "/");
                    let parent = parent.trim_matches('/').to_string();
                    let src = if win_shell::is_mtp_token(&body.source_path) {
                        match win_shell::stage_pending_token(&body.source_path, &state.progress) {
                            Ok(pf) => pf.path().to_path_buf(),
                            Err(e) if e == CANCELLED_ERR => {
                                let _ = req.respond(json_response(
                                    200,
                                    &json!({ "cancelled": true, "message": "Operation cancelled." }),
                                ));
                                return;
                            }
                            Err(e) => {
                                let _ = req.respond(err_response(400, e));
                                return;
                            }
                        }
                    } else {
                        PathBuf::from(&body.source_path)
                    };
                    let sub_name = src
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "folder".into());
                    let rel_prefix = {
                        let p_sub = parent
                            .split_once('/')
                            .map(|(_, s)| s.trim_matches('/').to_string())
                            .unwrap_or_default();
                        if p_sub.is_empty() {
                            sub_name.clone()
                        } else {
                            format!("{p_sub}/{sub_name}")
                        }
                    };
                    let entries = collect_folder_queue_entries(&src, &rel_prefix);
                    let total_entries = entries.len();
                    let q_job_id = if !entries.is_empty() {
                        Some(
                            state
                                .upload_queue
                                .save_new_for_user(&user.id, "folder_nested", &parent, &src.to_string_lossy(), entries)
                                .id,
                        )
                    } else {
                        None
                    };
                    let q_ctx = q_job_id.as_deref().map(|id| (&state.upload_queue, id));
                    let task = state.tasks.spawn_task(
                        "upload",
                        format!("Uploading subfolder '{}'...", sub_name),
                        total_entries,
                    );
                    let _tg = OwnedTaskGuard::new(task.clone());
                    let res = match state.supabase {
                        Some(ref sb) => sb.upload_folder_into_parent_with_queue(
                            &tok,
                            &parent,
                            &src,
                            &user.username,
                            &task,
                            q_ctx,
                        ),
                        None => {
                            let _pg = ProgressGuard::start(
                                &state.progress,
                                "upload",
                                format!("Uploading folder '{}' into '{}'...", sub_name, parent),
                                0,
                            );
                            let dst_parent = crate::storage::resolve_safe_path(&state.data_dir, &parent)
                                .unwrap_or_else(|_| state.data_dir.join(&parent));
                            apply_folder_upload(&dst_parent, &src, "create")
                        }
                    };
                    state.upload_queue.clear_for_user(&user.id);
                    win_shell::cleanup_if_mtp_temp(&src);
                    match res {
                        Ok(result) => json_response(200, &result),
                        Err(e) if e == CANCELLED_ERR => json_response(
                            200,
                            &json!({ "cancelled": true, "message": "Upload cancelled — all uploaded items were removed." }),
                        ),
                        Err(e) => err_response(400, e),
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/upload/files/pick-and-upload") => {
            match read_json_body::<PickFilesUploadReq>(&mut req) {
                Ok(body) => {
                    if body.folder_path.trim().is_empty() {
                        err_response(400, "Please open a folder first before uploading files.")
                    } else {
                        logger::log(
                            "UPLOAD",
                            &format!(
                                "files/pick-and-upload: opening picker for '{}'",
                                body.folder_path
                            ),
                        );
                        let picked = rfd::FileDialog::new()
                            .set_title(format!("Upload File(s) to {}", body.folder_path))
                            .pick_files();
                        match picked {
                            None => {
                                logger::log("UPLOAD", "files/pick-and-upload: cancelled");
                                json_response(200, &json!({ "cancelled": true }))
                            }
                            Some(files) => {
                                logger::log(
                                    "UPLOAD",
                                    &format!(
                                        "files/pick-and-upload: picked {} file(s)",
                                        files.len()
                                    ),
                                );
                                let entries = collect_file_queue_entries(&files, &body.folder_path);
                                let q_job_id = if !entries.is_empty() {
                                    Some(
                                        state
                                            .upload_queue
                                            .save_new_for_user(&user.id, "files", &body.folder_path, "", entries)
                                            .id,
                                    )
                                } else {
                                    None
                                };
                                let q_ctx = q_job_id.as_deref().map(|id| (&state.upload_queue, id));
                                let task = state.tasks.spawn_task(
                                    "upload",
                                    format!("Uploading {} file(s) to '{}'...", files.len(), body.folder_path),
                                    files.len(),
                                );
                                let _tg = OwnedTaskGuard::new(task.clone());
                                let res = match state.supabase {
                                    Some(ref sb) => sb.upload_files_to_folder_with_queue(
                                        &tok,
                                        &body.folder_path,
                                        &files,
                                        &user.username,
                                        &task,
                                        q_ctx,
                                    ),
                                    None => {
                                        let _pg = ProgressGuard::start(
                                            &state.progress,
                                            "upload",
                                            format!(
                                                "Uploading {} file(s) to '{}'",
                                                files.len(),
                                                body.folder_path
                                            ),
                                            0,
                                        );
                                        upload_files_to_folder(
                                            &state.data_dir,
                                            &body.folder_path,
                                            &files,
                                        )
                                        .map(|result| {
                                            state.metadata.record_files_uploaded(
                                                &result.folder_name,
                                                &result.uploaded,
                                                &user.username,
                                            );
                                            result
                                        })
                                    }
                                };
                                state.upload_queue.clear_for_user(&user.id);
                                match res {
                                    Ok(result) => {
                                        if !result.uploaded.is_empty() {
                                            state.undo.push_undo(
                                                &user.id,
                                                UndoAction::UploadedFiles {
                                                    folder: result.folder_name.clone(),
                                                    names: result.uploaded.clone(),
                                                },
                                            );
                                        }
                                        json_response(
                                            200,
                                            &json!({ "cancelled": false, "result": result }),
                                        )
                                    }
                                    Err(e) if e == CANCELLED_ERR => json_response(
                                        200,
                                        &json!({ "cancelled": true, "message": "Upload cancelled — all uploaded files were removed." }),
                                    ),
                                    Err(e) => err_response(400, e),
                                }
                            }
                        }
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/upload/files/upload-paths") => {
            match read_json_body::<UploadFilePathsReq>(&mut req) {
                Ok(body) => {
                    if body.folder_path.trim().is_empty() {
                        err_response(400, "Please open a folder first before uploading files.")
                    } else {
                        let mut paths: Vec<PathBuf> = Vec::with_capacity(body.source_paths.len());
                        for sp in body.source_paths {
                            if win_shell::is_mtp_token(&sp) {
                                match win_shell::stage_pending_token(&sp, &state.progress) {
                                    Ok(pf) => paths.push(pf.path().to_path_buf()),
                                    Err(e) => {
                                        logger::log("MTP", &format!("files/upload-paths staging error: {e}"));
                                    }
                                }
                            } else {
                                paths.push(PathBuf::from(sp));
                            }
                        }
                        if paths.is_empty() {
                            let _ = req.respond(err_response(400, "No readable files were found."));
                            return;
                        }
                        let entries = collect_file_queue_entries(&paths, &body.folder_path);
                        let src_hint = paths
                            .first()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let q_job_id = if !entries.is_empty() {
                            Some(
                                state
                                    .upload_queue
                                    .save_new_for_user(&user.id, "files", &body.folder_path, &src_hint, entries)
                                    .id,
                            )
                        } else {
                            None
                        };
                        let q_ctx = q_job_id.as_deref().map(|id| (&state.upload_queue, id));
                        let task = state.tasks.spawn_task(
                            "upload",
                            format!("Uploading {} file(s) to '{}'...", paths.len(), body.folder_path),
                            paths.len(),
                        );
                        let _tg = OwnedTaskGuard::new(task.clone());
                        let res = match state.supabase {
                            Some(ref sb) => sb.upload_files_to_folder_with_queue(
                                &tok,
                                &body.folder_path,
                                &paths,
                                &user.username,
                                &task,
                                q_ctx,
                            ),
                            None => {
                                let _pg = ProgressGuard::start(
                                    &state.progress,
                                    "upload",
                                    format!(
                                        "Uploading {} file(s) to '{}'",
                                        paths.len(),
                                        body.folder_path
                                    ),
                                    0,
                                );
                                upload_files_to_folder(&state.data_dir, &body.folder_path, &paths)
                                    .map(|result| {
                                        state.metadata.record_files_uploaded(
                                            &result.folder_name,
                                            &result.uploaded,
                                            &user.username,
                                        );
                                        result
                                    })
                            }
                        };
                        state.upload_queue.clear_for_user(&user.id);
                        for p in &paths {
                            win_shell::cleanup_if_mtp_temp(p);
                        }
                        match res {
                            Ok(result) => {
                                if !result.uploaded.is_empty() {
                                    state.undo.push_undo(
                                        &user.id,
                                        UndoAction::UploadedFiles {
                                            folder: result.folder_name.clone(),
                                            names: result.uploaded.clone(),
                                        },
                                    );
                                }
                                json_response(200, &json!({ "result": result }))
                            }
                            Err(e) => err_response(400, e),
                        }
                    }
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/download") => match read_json_body::<DownloadReq>(&mut req) {
            Ok(body) => {
                sync_access_from_cloud(state, &tok);
                let is_admin = is_user_admin(state, &tok);
                let chk = state.access.check_access(
                    &body.path,
                    &user.id,
                    &user.username,
                    &user.email,
                    is_admin,
                );
                if !chk.allowed {
                    let _ = req.respond(err_access_denied(&chk.reason, chk.requires_password));
                    return;
                }
                let meta_res = match state.supabase {
                    Some(ref sb) => sb.get_metadata(&tok, &body.path),
                    None => get_metadata(&state.data_dir, &body.path),
                };
                match meta_res {
                    Ok(meta) => {
                        if meta.item_type == "file" {
                            let dest = rfd::FileDialog::new()
                                .set_title("Save File As")
                                .set_file_name(&meta.name)
                                .save_file();
                            match dest {
                                None => json_response(200, &json!({ "cancelled": true })),
                                Some(dest_path) => {
                                    let save_res = match state.supabase {
                                        Some(ref sb) => sb.download_file_to(
                                            &tok,
                                            &body.path,
                                            &dest_path,
                                            &user.username,
                                            &state.progress,
                                        ),
                                        None => {
                                            let _pg = ProgressGuard::start(
                                                &state.progress,
                                                "download",
                                                format!("Downloading '{}'", meta.name),
                                                0,
                                            );
                                            download_file_to(
                                                &state.data_dir,
                                                &body.path,
                                                &dest_path,
                                            )
                                            .map(|saved| {
                                                state.metadata.record_downloaded(
                                                    &meta.relative_path,
                                                    &user.username,
                                                    "file",
                                                );
                                                saved
                                            })
                                        }
                                    };
                                    match save_res {
                                        Ok(saved) => json_response(
                                            200,
                                            &json!({
                                                "cancelled": false,
                                                "saved_path": saved,
                                                "message": format!("Downloaded '{}' successfully.", meta.name)
                                            }),
                                        ),
                                        Err(e) => err_response(500, e),
                                    }
                                }
                            }
                        } else {
                            let fmt = body.format.as_deref().unwrap_or("zip");
                            if fmt == "folder" {
                                let dest = rfd::FileDialog::new()
                                    .set_title("Choose Destination Folder")
                                    .pick_folder();
                                match dest {
                                    None => json_response(200, &json!({ "cancelled": true })),
                                    Some(dest_dir) => {
                                        let save_res = match state.supabase {
                                            Some(ref sb) => sb.download_folder_copy(
                                                &tok,
                                                &body.path,
                                                &dest_dir,
                                                &user.username,
                                                &state.progress,
                                            ),
                                            None => {
                                                let _pg = ProgressGuard::start(
                                                    &state.progress,
                                                    "download",
                                                    format!("Saving folder '{}'", meta.name),
                                                    0,
                                                );
                                                download_folder_copy(
                                                    &state.data_dir,
                                                    &body.path,
                                                    &dest_dir,
                                                )
                                                .map(|saved| {
                                                    state.metadata.record_downloaded(
                                                        &meta.relative_path,
                                                        &user.username,
                                                        "folder",
                                                    );
                                                    saved
                                                })
                                            }
                                        };
                                        match save_res {
                                            Ok(saved) => json_response(
                                                200,
                                                &json!({
                                                    "cancelled": false,
                                                    "saved_path": saved,
                                                    "message": format!("Saved folder '{}' successfully.", meta.name)
                                                }),
                                            ),
                                            Err(e) => err_response(500, e),
                                        }
                                    }
                                }
                            } else {
                                let zip_name = format!("{}.zip", meta.name);
                                let dest = rfd::FileDialog::new()
                                    .set_title("Save Folder as ZIP")
                                    .set_file_name(&zip_name)
                                    .add_filter("ZIP Archive", &["zip"])
                                    .save_file();
                                match dest {
                                    None => json_response(200, &json!({ "cancelled": true })),
                                    Some(dest_zip) => {
                                        let save_res = match state.supabase {
                                            Some(ref sb) => sb.download_folder_as_zip(
                                                &tok,
                                                &body.path,
                                                &dest_zip,
                                                &user.username,
                                                &state.progress,
                                            ),
                                            None => {
                                                let _pg = ProgressGuard::start(
                                                    &state.progress,
                                                    "download",
                                                    format!("Downloading '{}.zip'", meta.name),
                                                    0,
                                                );
                                                download_folder_as_zip(
                                                    &state.data_dir,
                                                    &body.path,
                                                    &dest_zip,
                                                )
                                                .map(|saved| {
                                                    state.metadata.record_downloaded(
                                                        &meta.relative_path,
                                                        &user.username,
                                                        "zip",
                                                    );
                                                    saved
                                                })
                                            }
                                        };
                                        match save_res {
                                            Ok(saved) => json_response(
                                                200,
                                                &json!({
                                                    "cancelled": false,
                                                    "saved_path": saved,
                                                    "message": format!("Downloaded '{}.zip' successfully.", meta.name)
                                                }),
                                            ),
                                            Err(e) => err_response(500, e),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => err_response(404, e),
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Post, "/api/open-url") => match read_json_body::<OpenUrlReq>(&mut req) {
            Ok(body) => {
                let url = body.url.trim();
                if url.starts_with("https://") || url.starts_with("http://") {
                    match Command::new("rundll32")
                        .args(["url.dll,FileProtocolHandler", url])
                        .spawn()
                    {
                        Ok(_) => json_response(200, &json!({ "ok": true })),
                        Err(e) => err_response(500, format!("Failed to open browser: {e}")),
                    }
                } else {
                    err_response(400, "Only http:// and https:// URLs are allowed.")
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Post, "/api/reveal") => match read_json_body::<RevealReq>(&mut req) {
            Ok(body) => {
                let target = PathBuf::from(&body.path);
                if target.exists() {
                    let arg = format!("/select,{}", target.display());
                    let _ = Command::new("explorer.exe").arg(arg).spawn();
                    json_response(200, &json!({ "ok": true }))
                } else {
                    err_response(404, "Path does not exist.")
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Post, "/api/delete") => match read_json_body::<DeleteReq>(&mut req) {
            Ok(body) => {
                sync_access_from_cloud(state, &tok);
                let is_admin = is_user_admin(state, &tok);
                let chk = state.access.check_access(
                    &body.path,
                    &user.id,
                    &user.username,
                    &user.email,
                    is_admin,
                );
                if !chk.allowed {
                    let _ = req.respond(err_access_denied(&chk.reason, chk.requires_password));
                    return;
                }
                let backup = backup_before_delete(state, &tok, &body.path, &user.username);
                let task = state.tasks.spawn_task(
                    "delete",
                    format!("Deleting '{}'...", body.path),
                    0,
                );
                let _tg = OwnedTaskGuard::new(task.clone());
                let res = match state.supabase {
                    Some(ref sb) => sb.delete_item_tracked(
                        &tok,
                        &body.path,
                        &user.username,
                        &task,
                        Some(&state.upload_queue),
                    ),
                    None => {
                        let _pg = ProgressGuard::start(
                            &state.progress,
                            "delete",
                            format!("Deleting '{}'", body.path),
                            0,
                        );
                        delete_item(&state.data_dir, &body.path).map(|result| {
                            state.metadata.record_deleted(
                                &result.relative_path,
                                &result.item_type,
                                &result.name,
                                &user.username,
                            );
                            result
                        })
                    }
                };
                match res {
                    Ok(result) => {
                        if let Some(act) = backup {
                            state.undo.push_undo(&user.id, act);
                        }
                        json_response(200, &result)
                    }
                    Err(e) if e == CANCELLED_ERR => {
                        logger::log("CANCEL", &format!("Delete cancelled for '{}'", body.path));
                        json_response(
                            200,
                            &json!({ "cancelled": true, "message": "Delete cancelled." }),
                        )
                    }
                    Err(e) => err_response(400, e),
                }
            }
            Err(e) => err_response(400, e),
        },

        (Method::Get, "/api/clipboard/paths") => {
            let items = read_clipboard_paths();
            json_response(200, &json!({ "items": items }))
        }

        (Method::Post, "/api/undo") => match state.undo.pop_undo(&user.id) {
            None => err_response(400, "Nothing to undo."),
            Some(action) => match execute_inverse_action(state, &tok, &user, action, false) {
                Ok((msg, redo_opt)) => {
                    if let Some(redo_act) = redo_opt {
                        state.undo.push_redo(&user.id, redo_act);
                    }
                    json_response(200, &json!({ "message": msg }))
                }
                Err(e) => err_response(400, e),
            },
        },

        (Method::Get, "/api/admin/storage-status") => match state.supabase {
            Some(ref sb) => match sb.get_admin_storage_status(&tok) {
                Ok(v) => json_response(200, &v),
                Err(_) => json_response(
                    200,
                    &json!({
                        "is_admin": false,
                        "has_default_oauth": false,
                        "default_client_id": "",
                        "default_client_secret": ""
                    }),
                ),
            },
            None => json_response(
                200,
                &json!({
                    "is_admin": false,
                    "has_default_oauth": false,
                    "default_client_id": "",
                    "default_client_secret": ""
                }),
            ),
        },

        (Method::Post, "/api/admin/storage/add-gdrive") => {
            match read_json_body::<Value>(&mut req) {
                Ok(body) => match state.supabase {
                    Some(ref sb) => match sb.admin_add_gdrive(&tok, &body) {
                        Ok(v) => json_response(200, &v),
                        Err(e) => err_response(400, e),
                    },
                    None => err_response(
                        400,
                        "Adding Google Drive storage is only available in Cloud (Supabase) mode.",
                    ),
                },
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/admin/storage/inspect-remove") => {
            match read_json_body::<RemoveGDriveReq>(&mut req) {
                Ok(body) => match state.supabase {
                    Some(ref sb) => match sb.inspect_drive_removal(&tok, &body.account_id) {
                        Ok(v) => json_response(200, &v),
                        Err(e) => err_response(400, e),
                    },
                    None => err_response(400, "Only available in Cloud mode."),
                },
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/admin/storage/migrate-remove") => {
            match read_json_body::<MigrateRemoveGDriveReq>(&mut req) {
                Ok(body) => match state.supabase {
                    Some(ref _sb) => {
                        let task = state.tasks.spawn_task_for_user(
                            &user.id,
                            if body.migrate { "migrate" } else { "delete" },
                            format!("Removing Google Drive #{}...", body.account_id),
                            0,
                        );
                        let tid = task.task_id().to_string();
                        let st_bg = Arc::clone(state);
                        let tok_bg = tok.clone();
                        let acc_bg = body.account_id.clone();
                        let migrate_bg = body.migrate;
                        let uid_bg = user.id.clone();
                        std::thread::spawn(move || {
                            let Some(ref sb_bg) = st_bg.supabase else {
                                task.finish_with_outcome("failed", "Cloud backend unavailable.");
                                return;
                            };
                            match sb_bg.migrate_and_remove_drive(
                                &tok_bg,
                                &acc_bg,
                                migrate_bg,
                                &uid_bg,
                                &st_bg.upload_queue,
                                &task,
                            ) {
                                Ok(v) => {
                                    let msg = v
                                        .get("message")
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("Google Drive storage removed.")
                                        .to_string();
                                    task.finish_with_outcome("completed", &msg);
                                    sb_bg.append_notification(
                                        &tok_bg,
                                        &uid_bg,
                                        "completed",
                                        &format!("Removed Google Drive #{acc_bg}"),
                                        &msg,
                                    );
                                }
                                Err(e) if e == CANCELLED_ERR => {
                                    let msg = "Migration cancelled — source Google Drive stays connected.";
                                    task.finish_with_outcome("cancelled", msg);
                                    sb_bg.append_notification(
                                        &tok_bg,
                                        &uid_bg,
                                        "cancelled",
                                        &format!("Cancelled Google Drive #{acc_bg} removal"),
                                        msg,
                                    );
                                }
                                Err(e) => {
                                    logger::log("MIGRATE", &format!("Migrate-remove error: {e}"));
                                    task.finish_with_outcome("failed", &e);
                                    sb_bg.append_notification(
                                        &tok_bg,
                                        &uid_bg,
                                        "failed",
                                        &format!("Failed removing Google Drive #{acc_bg}"),
                                        &e,
                                    );
                                }
                            }
                        });
                        json_response(
                            202,
                            &json!({
                                "ok": true,
                                "accepted": true,
                                "task_id": tid,
                                "message": format!("Removing Google Drive #{} in the background...", body.account_id)
                            }),
                        )
                    }
                    None => err_response(400, "Only available in Cloud mode."),
                },
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/admin/storage/remove-gdrive") => {
            match read_json_body::<RemoveGDriveReq>(&mut req) {
                Ok(body) => match state.supabase {
                    Some(ref sb) => match sb.admin_remove_gdrive(&tok, &body.account_id) {
                        Ok(v) => json_response(200, &v),
                        Err(e) => err_response(400, e),
                    },
                    None => err_response(
                        400,
                        "Removing Google Drive storage is only available in Cloud (Supabase) mode.",
                    ),
                },
                Err(e) => err_response(400, e),
            }
        }

        (Method::Get, "/api/notifications") => {
            let list = match state.supabase {
                Some(ref sb) => sb.list_notifications(&tok, &user.id),
                None => Vec::new(),
            };
            let unread_count = list
                .iter()
                .filter(|v| !v.get("read").and_then(|r| r.as_bool()).unwrap_or(false))
                .count();
            json_response(
                200,
                &json!({
                    "notifications": list,
                    "unread_count": unread_count
                }),
            )
        }

        (Method::Post, "/api/notifications/add") => {
            #[derive(Deserialize)]
            struct AddNotifReq {
                category: Option<String>,
                title: String,
                message: Option<String>,
            }
            match read_json_body::<AddNotifReq>(&mut req) {
                Ok(body) => {
                    if let Some(ref sb) = state.supabase {
                        sb.append_notification(
                            &tok,
                            &user.id,
                            body.category.as_deref().unwrap_or("info"),
                            &body.title,
                            body.message.as_deref().unwrap_or(""),
                        );
                    }
                    json_response(200, &json!({ "ok": true }))
                }
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/notifications/read-all") => match state.supabase {
            Some(ref sb) => match sb.mark_all_notifications_read(&tok, &user.id) {
                Ok(()) => json_response(200, &json!({ "ok": true })),
                Err(e) => err_response(500, e),
            },
            None => json_response(200, &json!({ "ok": true })),
        },

        (Method::Post, "/api/notifications/clear") => match state.supabase {
            Some(ref sb) => match sb.clear_notifications(&tok, &user.id) {
                Ok(()) => json_response(200, &json!({ "ok": true })),
                Err(e) => err_response(500, e),
            },
            None => json_response(200, &json!({ "ok": true })),
        },

        (Method::Post, "/api/sync-gdrive") => match state.supabase {
            Some(ref sb) => match sb.sync_from_gdrive(&tok) {
                Ok(v) => json_response(200, &v),
                Err(e) => err_response(500, e),
            },
            None => json_response(
                200,
                &json!({
                    "synced_folders": 0,
                    "synced_files": 0,
                    "accounts_checked": 0,
                    "message": "Local mode — nothing to sync."
                }),
            ),
        },

        (Method::Get, "/api/admin/members") => match state.supabase {
            Some(ref sb) => match sb.admin_list_members(&tok) {
                Ok(v) => json_response(200, &v),
                Err(e) => err_response(403, e),
            },
            None => err_response(400, "Admin panel is only available in Cloud (Supabase) mode."),
        },

        (Method::Post, "/api/admin/members/role") => {
            match read_json_body::<SetMemberRoleReq>(&mut req) {
                Ok(body) => match state.supabase {
                    Some(ref sb) => {
                        match sb.admin_set_member_role(&tok, &body.user_id, body.is_admin) {
                            Ok(v) => json_response(200, &v),
                            Err(e) => err_response(400, e),
                        }
                    }
                    None => err_response(
                        400,
                        "Admin panel is only available in Cloud (Supabase) mode.",
                    ),
                },
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/admin/members/remove") => {
            match read_json_body::<RemoveMemberReq>(&mut req) {
                Ok(body) => match state.supabase {
                    Some(ref sb) => match sb.admin_remove_member(&tok, &body.user_id) {
                        Ok(v) => json_response(200, &v),
                        Err(e) => err_response(400, e),
                    },
                    None => err_response(
                        400,
                        "Admin panel is only available in Cloud (Supabase) mode.",
                    ),
                },
                Err(e) => err_response(400, e),
            }
        }

        (Method::Post, "/api/redo") => match state.undo.pop_redo(&user.id) {
            None => err_response(400, "Nothing to redo."),
            Some(action) => match execute_inverse_action(state, &tok, &user, action, true) {
                Ok((msg, undo_opt)) => {
                    if let Some(undo_act) = undo_opt {
                        state.undo.push_undo_without_clearing_redo(&user.id, undo_act);
                    }
                    json_response(200, &json!({ "message": msg }))
                }
                Err(e) => err_response(400, e),
            },
        },

        _ => err_response(404, "Not found."),
    };

    let _ = req.respond(resp);
}

pub fn start_local_server(state: Arc<AppState>) -> Result<u16, String> {
    let server = Server::http("127.0.0.1:0")
        .map_err(|e| format!("Failed to start local server: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| "Could not determine server port".to_string())?;

    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let st = Arc::clone(&state);
            std::thread::spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handle_request(&st, req);
                }));
                if let Err(payload) = res {
                    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                        s.to_string()
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "unknown panic".to_string()
                    };
                    logger::log("HTTP_PANIC", &msg);
                }
            });
        }
    });

    Ok(port)
}
