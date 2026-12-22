use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::metadata::{ActivityEvent, MetadataStore};
use crate::search::normalize_text;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderItem {
    pub name: String,
    pub relative_path: String,
    pub full_path: String,
    pub file_count: usize,
    pub total_size_bytes: u64,
    pub total_size_human: String,
    pub created_at: String,
    pub modified_at: String,
    pub created_by: Option<String>,
    pub uploaded_by: Option<String>,
    pub modified_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileItem {
    pub name: String,
    pub relative_path: String,
    pub full_path: String,
    pub parent_folder: String,
    pub extension: String,
    pub size_bytes: u64,
    pub size_human: String,
    pub created_at: String,
    pub modified_at: String,
    pub created_by: Option<String>,
    pub uploaded_by: Option<String>,
    pub modified_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderContents {
    pub folder: String,
    pub subfolders: Vec<FolderItem>,
    pub files: Vec<FileItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemMetadata {
    pub name: String,
    pub item_type: String, // "folder" | "file"
    pub relative_path: String,
    pub full_path: String,
    pub storage_location: String,
    pub parent_folder: String,
    pub extension: String,
    pub size_bytes: u64,
    pub size_human: String,
    pub created_by: String,
    pub created_at: String,
    pub uploaded_by: String,
    pub uploaded_at: String,
    pub modified_by: String,
    pub modified_at: String,
    pub last_downloaded_by: String,
    pub last_downloaded_at: String,
    pub download_count: u64,
    pub sha256: Option<String>,
    pub activity: Vec<ActivityEvent>,
    pub file_count: usize,
    pub files: Vec<FileItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFileEntry {
    pub relative_path: String,
    pub size_bytes: u64,
    pub size_human: String,
    pub existing_size_bytes: Option<u64>,
    pub existing_size_human: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderUploadInspection {
    /// "ready" | "exact_duplicate" | "conflict_different_files"
    pub status: String,
    pub source_path: String,
    pub folder_name: String,
    pub existing_folder_name: Option<String>,
    pub message: String,
    pub total_source_files: usize,
    pub new_files: Vec<DiffFileEntry>,
    pub modified_files: Vec<DiffFileEntry>,
    pub existing_only_files: Vec<DiffFileEntry>,
    pub identical_files: Vec<DiffFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderUploadResult {
    pub folder_name: String,
    pub mode: String,
    pub copied_files: usize,
    pub copied_relative_paths: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileUploadResult {
    pub folder_name: String,
    pub uploaded: Vec<String>,
    pub already_exists: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteResult {
    pub item_type: String, // "folder" | "file"
    pub name: String,
    pub relative_path: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageBreakdown {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub is_active: bool,
    pub removable: bool,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub limit_bytes: u64,
    pub used_human: String,
    pub free_human: String,
    pub limit_human: String,
    pub percent: f64,
    pub file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageUsage {
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub limit_bytes: u64,
    pub used_human: String,
    pub free_human: String,
    pub limit_human: String,
    pub percent: f64,
    pub total_files: usize,
    pub total_folders: usize,
    pub plan_label: String,
    pub storages: Vec<StorageBreakdown>,
}

pub fn make_storage_breakdown(
    id: impl Into<String>,
    name: impl Into<String>,
    subtitle: impl Into<String>,
    is_active: bool,
    used_bytes: u64,
    limit_bytes: u64,
    file_count: usize,
) -> StorageBreakdown {
    let safe_limit = limit_bytes.max(1);
    let free_bytes = safe_limit.saturating_sub(used_bytes);
    let pct = ((used_bytes as f64 / safe_limit as f64) * 100.0).min(100.0);
    let percent = (pct * 100.0).round() / 100.0;
    StorageBreakdown {
        id: id.into(),
        name: name.into(),
        subtitle: subtitle.into(),
        is_active,
        removable: false,
        used_bytes,
        free_bytes,
        limit_bytes: safe_limit,
        used_human: format_size(used_bytes),
        free_human: format_size(free_bytes),
        limit_human: format_size(safe_limit),
        percent,
        file_count,
    }
}

pub fn build_storage_usage(
    used_bytes: u64,
    limit_bytes: u64,
    total_files: usize,
    total_folders: usize,
    plan_label: String,
    storages: Vec<StorageBreakdown>,
) -> StorageUsage {
    let safe_limit = limit_bytes.max(1);
    let free_bytes = safe_limit.saturating_sub(used_bytes);
    let pct = ((used_bytes as f64 / safe_limit as f64) * 100.0).min(100.0);
    let percent = (pct * 100.0).round() / 100.0;
    StorageUsage {
        used_bytes,
        free_bytes,
        limit_bytes: safe_limit,
        used_human: format_size(used_bytes),
        free_human: format_size(free_bytes),
        limit_human: format_size(safe_limit),
        percent,
        total_files,
        total_folders,
        plan_label,
        storages,
    }
}

pub fn get_local_storage_usage(data_dir: &Path, limit_bytes: u64) -> Result<StorageUsage, String> {
    let folders = list_root_folders(data_dir)?;
    let total_folders = folders.len();
    let total_files: usize = folders.iter().map(|f| f.file_count).sum();
    let used_bytes: u64 = folders.iter().map(|f| f.total_size_bytes).sum();
    let local_item = make_storage_breakdown(
        "local",
        "Local Storage",
        data_dir.to_string_lossy().to_string(),
        true,
        used_bytes,
        limit_bytes,
        total_files,
    );
    Ok(build_storage_usage(
        used_bytes,
        limit_bytes,
        total_files,
        total_folders,
        "Local Storage".into(),
        vec![local_item],
    ))
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_time(st: io::Result<SystemTime>) -> String {
    match st {
        Ok(t) => {
            let dt: DateTime<Local> = DateTime::from(t);
            dt.format("%Y-%m-%d %H:%M").to_string()
        }
        Err(_) => "—".into(),
    }
}

pub fn resolve_safe_path(data_dir: &Path, relative: &str) -> Result<PathBuf, String> {
    let trimmed = relative.trim().trim_start_matches(['/', '\\']);
    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => return Err("Invalid path.".into()),
        }
    }
    Ok(data_dir.join(clean))
}

pub fn validate_folder_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Folder name cannot be empty.".into());
    }
    let forbidden = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
    if trimmed.chars().any(|c| forbidden.contains(&c)) {
        return Err("Folder name contains invalid characters (\\ / : * ? \" < > |).".into());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Invalid folder name.".into());
    }
    Ok(trimmed.to_string())
}

fn build_file_item(data_dir: &Path, path: &Path) -> Option<FileItem> {
    let meta = fs::metadata(path).ok()?;
    let rel = path.strip_prefix(data_dir).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let parent_folder = rel
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let name = path.file_name()?.to_string_lossy().to_string();
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    let size_bytes = meta.len();

    Some(FileItem {
        name,
        relative_path: rel_str,
        full_path: path.to_string_lossy().to_string(),
        parent_folder,
        extension,
        size_bytes,
        size_human: format_size(size_bytes),
        created_at: format_time(meta.created()),
        modified_at: format_time(meta.modified()),
        created_by: None,
        uploaded_by: None,
        modified_by: None,
    })
}

pub fn enrich_folders_with_audit(folders: &mut [FolderItem], store: &MetadataStore) {
    for f in folders {
        if let Some(rec) = store.get(&f.relative_path) {
            f.created_by = rec.created_by;
            f.uploaded_by = rec.uploaded_by;
            f.modified_by = rec.modified_by;
            if let Some(c) = rec.created_at {
                f.created_at = c;
            }
            if let Some(m) = rec.modified_at {
                f.modified_at = m;
            }
        }
    }
}

pub fn enrich_files_with_audit(files: &mut [FileItem], store: &MetadataStore) {
    for f in files {
        if let Some(rec) = store.get(&f.relative_path) {
            f.created_by = rec.created_by;
            f.uploaded_by = rec.uploaded_by;
            f.modified_by = rec.modified_by;
            if let Some(c) = rec.created_at {
                f.created_at = c;
            }
            if let Some(m) = rec.modified_at {
                f.modified_at = m;
            }
        }
    }
}

pub fn enrich_metadata_with_audit(meta: &mut ItemMetadata, store: &MetadataStore) {
    if let Some(rec) = store.get(&meta.relative_path) {
        if let Some(v) = rec.created_by {
            meta.created_by = v;
        }
        if let Some(v) = rec.created_at {
            meta.created_at = v;
        }
        if let Some(v) = rec.uploaded_by {
            meta.uploaded_by = v;
        }
        if let Some(v) = rec.uploaded_at {
            meta.uploaded_at = v;
        }
        if let Some(v) = rec.modified_by {
            meta.modified_by = v;
        }
        if let Some(v) = rec.modified_at {
            meta.modified_at = v;
        }
        if let Some(v) = rec.last_downloaded_by {
            meta.last_downloaded_by = v;
        }
        if let Some(v) = rec.last_downloaded_at {
            meta.last_downloaded_at = v;
        }
        meta.download_count = rec.download_count;
        meta.activity = rec.activity;
    }
    enrich_files_with_audit(&mut meta.files, store);
}

pub fn list_root_folders(data_dir: &Path) -> Result<Vec<FolderItem>, String> {
    if !data_dir.exists() {
        fs::create_dir_all(data_dir).map_err(|e| format!("Cannot create data_dir: {e}"))?;
    }

    let mut folders = Vec::new();
    let entries = fs::read_dir(data_dir).map_err(|e| format!("Failed to read data_dir: {e}"))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        let mut file_count = 0usize;
        let mut total_size = 0u64;
        for sub in WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
            if sub.file_type().is_file() {
                file_count += 1;
                if let Ok(m) = sub.metadata() {
                    total_size += m.len();
                }
            }
        }
        folders.push(FolderItem {
            name: name.clone(),
            relative_path: name,
            full_path: path.to_string_lossy().to_string(),
            file_count,
            total_size_bytes: total_size,
            total_size_human: format_size(total_size),
            created_at: format_time(meta.created()),
            modified_at: format_time(meta.modified()),
            created_by: None,
            uploaded_by: None,
            modified_by: None,
        });
    }

    folders.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(folders)
}

pub fn list_folder_contents(data_dir: &Path, folder_rel: &str) -> Result<FolderContents, String> {
    let trimmed = folder_rel.trim().replace('\\', "/");
    let trimmed = trimmed.trim_matches('/').to_string();
    let folder_path = resolve_safe_path(data_dir, &trimmed)?;
    if !folder_path.exists() || !folder_path.is_dir() {
        return Err(format!("Folder '{}' not found.", trimmed));
    }

    let mut subfolders = Vec::new();
    let mut files = Vec::new();
    let entries =
        fs::read_dir(&folder_path).map_err(|e| format!("Failed to read folder '{}': {e}", trimmed))?;

    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            let rel_path = if trimmed.is_empty() {
                name.clone()
            } else {
                format!("{trimmed}/{name}")
            };
            let mut file_count = 0usize;
            let mut total_size = 0u64;
            for sub in WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
                if sub.file_type().is_file() {
                    file_count += 1;
                    if let Ok(m) = sub.metadata() {
                        total_size += m.len();
                    }
                }
            }
            subfolders.push(FolderItem {
                name,
                relative_path: rel_path,
                full_path: path.to_string_lossy().to_string(),
                file_count,
                total_size_bytes: total_size,
                total_size_human: format_size(total_size),
                created_at: format_time(meta.created()),
                modified_at: format_time(meta.modified()),
                created_by: None,
                uploaded_by: None,
                modified_by: None,
            });
        } else if path.is_file() {
            if let Some(item) = build_file_item(data_dir, &path) {
                files.push(item);
            }
        }
    }

    subfolders.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(FolderContents {
        folder: trimmed,
        subfolders,
        files,
    })
}

pub fn create_folder_at(
    data_dir: &Path,
    parent_path: &str,
    folder_name: &str,
) -> Result<FolderItem, String> {
    let parent_trimmed = parent_path.trim().replace('\\', "/");
    let parent_trimmed = parent_trimmed.trim_matches('/');
    if parent_trimmed.is_empty() {
        return create_folder(data_dir, folder_name);
    }

    let clean_name = validate_folder_name(folder_name)?;
    let parent_dir = resolve_safe_path(data_dir, parent_trimmed)?;
    if !parent_dir.exists() || !parent_dir.is_dir() {
        return Err(format!("Parent folder '{}' not found.", parent_trimmed));
    }
    if let Some(existing) = find_existing_root_folder(&parent_dir, &clean_name) {
        let ex_name = existing
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or(clean_name);
        return Err(format!("Folder '{}' already exists here.", ex_name));
    }

    let new_dir = parent_dir.join(&clean_name);
    fs::create_dir_all(&new_dir).map_err(|e| format!("Failed to create folder: {e}"))?;
    let meta = fs::metadata(&new_dir).map_err(|e| format!("Failed to read folder metadata: {e}"))?;
    let rel_path = format!("{parent_trimmed}/{clean_name}");

    Ok(FolderItem {
        name: clean_name,
        relative_path: rel_path,
        full_path: new_dir.to_string_lossy().to_string(),
        file_count: 0,
        total_size_bytes: 0,
        total_size_human: format_size(0),
        created_at: format_time(meta.created()),
        modified_at: format_time(meta.modified()),
        created_by: None,
        uploaded_by: None,
        modified_by: None,
    })
}

pub fn list_folder_files(data_dir: &Path, folder_rel: &str) -> Result<Vec<FileItem>, String> {
    let folder_path = resolve_safe_path(data_dir, folder_rel)?;
    if !folder_path.exists() || !folder_path.is_dir() {
        return Err(format!("Folder '{}' not found.", folder_rel));
    }

    let mut files = Vec::new();
    for entry in WalkDir::new(&folder_path)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            if let Some(item) = build_file_item(data_dir, entry.path()) {
                files.push(item);
            }
        }
    }

    files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(files)
}

pub fn get_metadata(data_dir: &Path, relative_path: &str) -> Result<ItemMetadata, String> {
    let full = resolve_safe_path(data_dir, relative_path)?;
    if !full.exists() {
        return Err(format!("Item '{}' not found.", relative_path));
    }
    let meta = fs::metadata(&full).map_err(|e| format!("Cannot read metadata: {e}"))?;
    let rel = full
        .strip_prefix(data_dir)
        .map_err(|_| "Invalid path.".to_string())?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let parent_folder = rel
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| rel_str.clone());

    if full.is_dir() {
        let files = list_folder_files(data_dir, &rel_str)?;
        let total_size: u64 = files.iter().map(|f| f.size_bytes).sum();
        Ok(ItemMetadata {
            name,
            item_type: "folder".into(),
            relative_path: rel_str,
            full_path: full.to_string_lossy().to_string(),
            storage_location: "Local Storage".into(),
            parent_folder,
            extension: String::new(),
            size_bytes: total_size,
            size_human: format_size(total_size),
            created_by: "Pre-existing / Local".into(),
            created_at: format_time(meta.created()),
            uploaded_by: "—".into(),
            uploaded_at: "—".into(),
            modified_by: "Pre-existing / Local".into(),
            modified_at: format_time(meta.modified()),
            last_downloaded_by: "—".into(),
            last_downloaded_at: "—".into(),
            download_count: 0,
            sha256: None,
            activity: Vec::new(),
            file_count: files.len(),
            files,
        })
    } else {
        let size_bytes = meta.len();
        let extension = full
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_default();
        let sha256 = hash_file(&full).ok().map(|(_, h)| h);
        let file_item = build_file_item(data_dir, &full);
        Ok(ItemMetadata {
            name,
            item_type: "file".into(),
            relative_path: rel_str,
            full_path: full.to_string_lossy().to_string(),
            storage_location: "Local Storage".into(),
            parent_folder,
            extension,
            size_bytes,
            size_human: format_size(size_bytes),
            created_by: "Pre-existing / Local".into(),
            created_at: format_time(meta.created()),
            uploaded_by: "—".into(),
            uploaded_at: "—".into(),
            modified_by: "Pre-existing / Local".into(),
            modified_at: format_time(meta.modified()),
            last_downloaded_by: "—".into(),
            last_downloaded_at: "—".into(),
            download_count: 0,
            sha256,
            activity: Vec::new(),
            file_count: 1,
            files: file_item.into_iter().collect(),
        })
    }
}

fn find_existing_root_folder(data_dir: &Path, folder_name: &str) -> Option<PathBuf> {
    let target_norm = normalize_text(folder_name);
    let entries = fs::read_dir(data_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case(folder_name) || normalize_text(&name) == target_norm {
                return Some(path);
            }
        }
    }
    None
}

pub fn create_folder(data_dir: &Path, folder_name: &str) -> Result<FolderItem, String> {
    let clean_name = validate_folder_name(folder_name)?;
    if !data_dir.exists() {
        fs::create_dir_all(data_dir).map_err(|e| format!("Failed to create data_dir: {e}"))?;
    }

    if let Some(existing) = find_existing_root_folder(data_dir, &clean_name) {
        let ex_name = existing
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or(clean_name);
        return Err(format!("Folder '{}' already exists.", ex_name));
    }

    let new_dir = data_dir.join(&clean_name);
    fs::create_dir_all(&new_dir).map_err(|e| format!("Failed to create folder: {e}"))?;
    let meta = fs::metadata(&new_dir).map_err(|e| format!("Failed to read folder metadata: {e}"))?;

    Ok(FolderItem {
        name: clean_name.clone(),
        relative_path: clean_name,
        full_path: new_dir.to_string_lossy().to_string(),
        file_count: 0,
        total_size_bytes: 0,
        total_size_human: format_size(0),
        created_at: format_time(meta.created()),
        modified_at: format_time(meta.modified()),
        created_by: None,
        uploaded_by: None,
        modified_by: None,
    })
}

pub fn hash_file(path: &Path) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("Cannot read '{}': {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Read error on '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

/// Maps lowercase normalized relative path -> (actual relative path, size_bytes, sha256_hex)
pub fn snapshot_folder(root: &Path) -> Result<BTreeMap<String, (String, u64, String)>, String> {
    let mut map = BTreeMap::new();
    for entry in WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            let rel = entry
                .path()
                .strip_prefix(root)
                .map_err(|e| format!("Path error: {e}"))?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let key = rel_str.to_lowercase();
            let (size, hash) = hash_file(entry.path())?;
            map.insert(key, (rel_str, size, hash));
        }
    }
    Ok(map)
}

pub fn inspect_folder_upload(
    data_dir: &Path,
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

    let existing_opt = find_existing_root_folder(data_dir, &folder_name);
    let existing_path = match existing_opt {
        None => {
            let new_files: Vec<DiffFileEntry> = src_snap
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
                message: "Folder does not exist yet and is ready to upload.".into(),
                total_source_files: src_snap.len(),
                new_files,
                modified_files: Vec::new(),
                existing_only_files: Vec::new(),
                identical_files: Vec::new(),
            });
        }
        Some(p) => p,
    };

    let existing_name = existing_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| folder_name.clone());

    let dst_snap = snapshot_folder(&existing_path)?;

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
            Some((_, ex_sz, ex_hash)) if ex_hash == hash => identical_files.push(DiffFileEntry {
                relative_path: rel.clone(),
                size_bytes: *sz,
                size_human: format_size(*sz),
                existing_size_bytes: Some(*ex_sz),
                existing_size_human: Some(format_size(*ex_sz)),
            }),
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
            existing_folder_name: Some(existing_name.clone()),
            message: format!(
                "Folder '{}' with these exact {} ({}) already exists.",
                existing_name,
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
        existing_folder_name: Some(existing_name.clone()),
        message: format!(
            "Folder '{}' already exists, but its files are different. Choose whether to replace the existing folder or add the new files into it.",
            existing_name
        ),
        total_source_files: src_snap.len(),
        new_files,
        modified_files,
        existing_only_files,
        identical_files,
    })
}

fn copy_dir_recursive_with_paths(
    src: &Path,
    dst: &Path,
    rel_prefix: &str,
) -> Result<Vec<String>, String> {
    fs::create_dir_all(dst).map_err(|e| format!("Failed to create '{}': {e}", dst.display()))?;
    let mut copied = Vec::new();
    for entry in WalkDir::new(src)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| format!("Path strip error: {e}"))?;
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| format!("Failed to create '{}': {e}", target.display()))?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create '{}': {e}", parent.display()))?;
            }
            fs::copy(entry.path(), &target)
                .map_err(|e| format!("Failed to copy '{}': {e}", rel.display()))?;
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if rel_prefix.is_empty() {
                copied.push(rel_s);
            } else {
                copied.push(format!("{rel_prefix}/{rel_s}"));
            }
        }
    }
    Ok(copied)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<usize, String> {
    Ok(copy_dir_recursive_with_paths(src, dst, "")?.len())
}

/// mode: "create" | "replace" | "add_new"
pub fn apply_folder_upload(
    data_dir: &Path,
    source_folder: &Path,
    mode: &str,
) -> Result<FolderUploadResult, String> {
    if !source_folder.exists() || !source_folder.is_dir() {
        return Err("Selected source is not a valid folder.".into());
    }

    let folder_name = source_folder
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "Cannot determine folder name.".to_string())?;

    let existing_opt = find_existing_root_folder(data_dir, &folder_name);

    // Guard against uploading a folder onto itself
    if let Some(ref ex) = existing_opt {
        if let (Ok(c_src), Ok(c_ex)) = (fs::canonicalize(source_folder), fs::canonicalize(ex)) {
            if c_src == c_ex {
                return Err("Source folder is the exact same folder already in storage.".into());
            }
        }
    }

    match mode {
        "create" => {
            if existing_opt.is_some() {
                return Err(format!("Folder '{}' already exists.", folder_name));
            }
            let target = data_dir.join(&folder_name);
            let copied_paths = copy_dir_recursive_with_paths(source_folder, &target, &folder_name)?;
            let copied = copied_paths.len();
            Ok(FolderUploadResult {
                folder_name: folder_name.clone(),
                mode: mode.into(),
                copied_files: copied,
                copied_relative_paths: copied_paths,
                message: format!("Uploaded folder '{}' ({} file(s)).", folder_name, copied),
            })
        }
        "replace" => {
            let target = existing_opt.unwrap_or_else(|| data_dir.join(&folder_name));
            let final_name = target
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| folder_name.clone());
            if target.exists() {
                fs::remove_dir_all(&target)
                    .map_err(|e| format!("Failed to remove old folder '{}': {e}", final_name))?;
            }
            let copied_paths = copy_dir_recursive_with_paths(source_folder, &target, &final_name)?;
            let copied = copied_paths.len();
            Ok(FolderUploadResult {
                folder_name: final_name.clone(),
                mode: mode.into(),
                copied_files: copied,
                copied_relative_paths: copied_paths,
                message: format!(
                    "Replaced folder '{}' with the uploaded folder ({} file(s)).",
                    final_name, copied
                ),
            })
        }
        "add_new" => {
            let target = existing_opt.unwrap_or_else(|| data_dir.join(&folder_name));
            let final_name = target
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| folder_name.clone());
            fs::create_dir_all(&target)
                .map_err(|e| format!("Failed to prepare folder '{}': {e}", final_name))?;

            let existing_snap = snapshot_folder(&target)?;
            let mut copied_paths = Vec::new();

            for entry in WalkDir::new(source_folder)
                .min_depth(1)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(source_folder)
                    .map_err(|e| format!("Path strip error: {e}"))?;
                let rel_s = rel.to_string_lossy().replace('\\', "/");
                let rel_key = rel_s.to_lowercase();

                if !existing_snap.contains_key(&rel_key) {
                    let dst_file = target.join(rel);
                    if let Some(parent) = dst_file.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            format!("Failed to create subfolder '{}': {e}", parent.display())
                        })?;
                    }
                    fs::copy(entry.path(), &dst_file)
                        .map_err(|e| format!("Failed to copy '{}': {e}", rel.display()))?;
                    copied_paths.push(format!("{final_name}/{rel_s}"));
                }
            }

            let copied = copied_paths.len();
            let msg = if copied == 0 {
                format!(
                    "No new files were added to '{}' (all uploaded file names already exist).",
                    final_name
                )
            } else {
                format!("Added {} new file(s) into folder '{}'.", copied, final_name)
            };

            Ok(FolderUploadResult {
                folder_name: final_name,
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
    data_dir: &Path,
    folder_rel: &str,
    source_files: &[PathBuf],
) -> Result<FileUploadResult, String> {
    let trimmed = folder_rel.trim();
    if trimmed.is_empty() {
        return Err("You must open a folder first before uploading files.".into());
    }

    let folder_path = resolve_safe_path(data_dir, trimmed)?;
    if !folder_path.exists() || !folder_path.is_dir() {
        return Err(format!("Target folder '{}' does not exist.", trimmed));
    }

    let mut uploaded = Vec::new();
    let mut already_exists = Vec::new();

    // Build set of existing filenames in this folder (case-insensitive)
    let mut existing_names: Vec<String> = fs::read_dir(&folder_path)
        .map_err(|e| format!("Failed to read folder: {e}"))?
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().to_lowercase())
        .collect();

    for src in source_files {
        if !src.exists() || !src.is_file() {
            continue;
        }
        let file_name = match src.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        let lower = file_name.to_lowercase();
        if existing_names.contains(&lower) {
            already_exists.push(file_name);
            continue;
        }

        let dest = folder_path.join(&file_name);
        fs::copy(src, &dest).map_err(|e| format!("Failed to upload '{}': {e}", file_name))?;
        existing_names.push(lower);
        uploaded.push(file_name);
    }

    let message = match (uploaded.len(), already_exists.len()) {
        (0, 0) => "No files selected.".into(),
        (u, 0) => format!("Uploaded {} file(s) into '{}'.", u, trimmed),
        (0, 1) => format!(
            "The file '{}' already exists in folder '{}'.",
            already_exists[0], trimmed
        ),
        (0, e) => format!(
            "{} file(s) already exist in folder '{}': {}.",
            e,
            trimmed,
            already_exists.join(", ")
        ),
        (u, e) => format!(
            "Uploaded {} file(s) into '{}'. Skipped {} existing file(s): {}.",
            u,
            trimmed,
            e,
            already_exists.join(", ")
        ),
    };

    Ok(FileUploadResult {
        folder_name: trimmed.to_string(),
        uploaded,
        already_exists,
        message,
    })
}

pub fn download_file_to(
    data_dir: &Path,
    relative_path: &str,
    destination_file: &Path,
) -> Result<String, String> {
    let src = resolve_safe_path(data_dir, relative_path)?;
    if !src.exists() || !src.is_file() {
        return Err("File not found.".into());
    }
    if let Some(parent) = destination_file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create destination dir: {e}"))?;
    }
    fs::copy(&src, destination_file).map_err(|e| format!("Failed to save file: {e}"))?;
    Ok(destination_file.to_string_lossy().to_string())
}

pub fn download_folder_as_zip(
    data_dir: &Path,
    relative_path: &str,
    destination_zip: &Path,
) -> Result<String, String> {
    let src = resolve_safe_path(data_dir, relative_path)?;
    if !src.exists() || !src.is_dir() {
        return Err("Folder not found.".into());
    }
    if let Some(parent) = destination_zip.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create destination dir: {e}"))?;
    }

    let zip_file = File::create(destination_zip).map_err(|e| format!("Cannot create zip: {e}"))?;
    let mut zip = ZipWriter::new(zip_file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let root_name = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "folder".into());

    let mut buffer = Vec::new();
    for entry in WalkDir::new(&src)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            let rel = entry
                .path()
                .strip_prefix(&src)
                .map_err(|e| format!("Path error: {e}"))?;
            let zip_entry_name = format!(
                "{}/{}",
                root_name,
                rel.to_string_lossy().replace('\\', "/")
            );
            zip.start_file(zip_entry_name, options)
                .map_err(|e| format!("Zip write error: {e}"))?;
            let mut f = File::open(entry.path()).map_err(|e| format!("Read error: {e}"))?;
            buffer.clear();
            f.read_to_end(&mut buffer)
                .map_err(|e| format!("Read error: {e}"))?;
            zip.write_all(&buffer)
                .map_err(|e| format!("Zip write error: {e}"))?;
        }
    }

    zip.finish().map_err(|e| format!("Failed to finalize zip: {e}"))?;
    Ok(destination_zip.to_string_lossy().to_string())
}

pub fn download_folder_copy(
    data_dir: &Path,
    relative_path: &str,
    destination_parent_dir: &Path,
) -> Result<String, String> {
    let src = resolve_safe_path(data_dir, relative_path)?;
    if !src.exists() || !src.is_dir() {
        return Err("Folder not found.".into());
    }
    let folder_name = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "Invalid folder name.".to_string())?;
    let dest = destination_parent_dir.join(&folder_name);
    copy_dir_recursive(&src, &dest)?;
    Ok(dest.to_string_lossy().to_string())
}

pub fn delete_item(data_dir: &Path, relative_path: &str) -> Result<DeleteResult, String> {
    let trimmed = relative_path.trim().trim_start_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Err("Cannot delete the root data directory.".into());
    }

    let target = resolve_safe_path(data_dir, trimmed)?;
    if target == data_dir {
        return Err("Cannot delete the root data directory.".into());
    }
    if !target.exists() {
        return Err(format!("Item '{}' not found.", trimmed));
    }

    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| trimmed.to_string());
    let rel_str = target
        .strip_prefix(data_dir)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| trimmed.to_string());

    if target.is_dir() {
        fs::remove_dir_all(&target)
            .map_err(|e| format!("Failed to delete folder '{}': {e}", name))?;
        Ok(DeleteResult {
            item_type: "folder".into(),
            name: name.clone(),
            relative_path: rel_str,
            message: format!("Deleted folder '{}'.", name),
        })
    } else {
        fs::remove_file(&target).map_err(|e| format!("Failed to delete file '{}': {e}", name))?;
        Ok(DeleteResult {
            item_type: "file".into(),
            name: name.clone(),
            relative_path: rel_str,
            message: format!("Deleted file '{}'.", name),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngCore;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut b = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut b);
        let p = std::env::temp_dir().join(format!("fr_storage_{tag}_{}", hex::encode(b)));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn folder_upload_exact_duplicate_and_diff_merge_replace() {
        let data = temp_dir("data");
        let src_root = temp_dir("src");
        let upload_dir = src_root.join("ProjectA");
        fs::create_dir_all(&upload_dir).unwrap();
        fs::write(upload_dir.join("a.txt"), b"hello").unwrap();
        fs::write(upload_dir.join("b.txt"), b"world").unwrap();

        // 1. Fresh folder -> ready
        let insp1 = inspect_folder_upload(&data, &upload_dir).unwrap();
        assert_eq!(insp1.status, "ready");
        apply_folder_upload(&data, &upload_dir, "create").unwrap();

        // 2. Exact same folder & files -> exact_duplicate
        let insp2 = inspect_folder_upload(&data, &upload_dir).unwrap();
        assert_eq!(insp2.status, "exact_duplicate");

        // 3. Add a new file & modify b.txt -> conflict_different_files
        fs::write(upload_dir.join("c.txt"), b"new_file").unwrap();
        fs::write(upload_dir.join("b.txt"), b"modified_world").unwrap();
        let insp3 = inspect_folder_upload(&data, &upload_dir).unwrap();
        assert_eq!(insp3.status, "conflict_different_files");
        assert_eq!(insp3.new_files.len(), 1);
        assert_eq!(insp3.modified_files.len(), 1);
        assert_eq!(insp3.identical_files.len(), 1);

        // 4. Add new files only -> c.txt added, b.txt untouched
        let add_res = apply_folder_upload(&data, &upload_dir, "add_new").unwrap();
        assert_eq!(add_res.copied_files, 1);
        assert!(data.join("ProjectA/c.txt").exists());
        assert_eq!(fs::read(data.join("ProjectA/b.txt")).unwrap(), b"world");

        // 5. Replace -> b.txt becomes modified_world
        let rep_res = apply_folder_upload(&data, &upload_dir, "replace").unwrap();
        assert_eq!(rep_res.copied_files, 3);
        assert_eq!(
            fs::read(data.join("ProjectA/b.txt")).unwrap(),
            b"modified_world"
        );

        let _ = fs::remove_dir_all(&data);
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    fn file_upload_requires_folder_and_blocks_duplicates() {
        let data = temp_dir("fdata");
        let src = temp_dir("fsrc");
        create_folder(&data, "Docs").unwrap();

        let f1 = src.join("report.txt");
        let f2 = src.join("notes.txt");
        fs::write(&f1, b"r1").unwrap();
        fs::write(&f2, b"n1").unwrap();

        // Must be inside a folder
        assert!(upload_files_to_folder(&data, "", &[f1.clone()]).is_err());

        // First upload succeeds
        let r1 = upload_files_to_folder(&data, "Docs", &[f1.clone()]).unwrap();
        assert_eq!(r1.uploaded, vec!["report.txt"]);
        assert!(r1.already_exists.is_empty());

        // Uploading f1 again + new f2 -> f1 flagged as already_exists, f2 uploaded
        let r2 = upload_files_to_folder(&data, "Docs", &[f1, f2]).unwrap();
        assert_eq!(r2.uploaded, vec!["notes.txt"]);
        assert_eq!(r2.already_exists, vec!["report.txt"]);

        let _ = fs::remove_dir_all(&data);
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn delete_file_and_folder_safely() {
        let data = temp_dir("del");
        create_folder(&data, "FolderA").unwrap();
        fs::write(data.join("FolderA/keep.txt"), b"1").unwrap();
        fs::write(data.join("FolderA/remove.txt"), b"2").unwrap();

        // Cannot delete root data_dir
        assert!(delete_item(&data, "").is_err());

        // Delete a single file
        let res_file = delete_item(&data, "FolderA/remove.txt").unwrap();
        assert_eq!(res_file.item_type, "file");
        assert!(!data.join("FolderA/remove.txt").exists());
        assert!(data.join("FolderA/keep.txt").exists());

        // Delete entire folder
        let res_folder = delete_item(&data, "FolderA").unwrap();
        assert_eq!(res_folder.item_type, "folder");
        assert!(!data.join("FolderA").exists());

        // Deleting nonexistent item returns error
        assert!(delete_item(&data, "FolderA").is_err());

        let _ = fs::remove_dir_all(&data);
    }
}
