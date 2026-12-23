//! Windows Shell / MTP (Android phone over USB) virtual folder & file staging.
//!
//! Android phones exposed over MTP have no Win32 drive letter path (`SIGDN_FILESYSPATH` fails)
//! and Explorer drag-and-drop omits `CF_HDROP`, supplying `Shell IDList Array` (CIDA) instead.
//! This module reads those items via `IShellItem` / `IEnumShellItems` / `IStream`, stages them
//! into a temporary directory under `%TEMP%\drive_vault_mtp_<uuid>` with live progress, and
//! provides cleanup once the upload completes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::progress::ProgressTracker;

pub const MTP_TOKEN_PREFIX: &str = "mtp://";
const TEMP_DIR_PREFIX: &str = "drive_vault_mtp_";
const FALLBACK_TEMP_FOLDER: &str = ".drive_vault_temp";
pub const STAGING_SAFETY_BUFFER_BYTES: u64 = 1_536 * 1024 * 1024; // 1.5 GB safety margin

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagingTier {
    /// Whole folder fits with 1.5 GB safety buffer — unplug allowed after staging finishes.
    Tier1WholeFolder,
    /// Largest file fits with 1.5 GB buffer — maximized batch staging, keep phone plugged in until done.
    Tier2MaximizedBatch,
    /// Largest file fits without full 1.5 GB buffer — 1-by-1 low-space mode.
    Tier3SingleFileLowSpace,
}

#[derive(Debug, Clone)]
pub struct DriveCandidate {
    pub letter: char,
    pub root: PathBuf,
    pub free_bytes: u64,
}

impl DriveCandidate {
    pub fn usable_bytes(&self) -> u64 {
        self.free_bytes.saturating_sub(STAGING_SAFETY_BUFFER_BYTES)
    }
    pub fn is_system_c(&self) -> bool {
        self.letter.eq_ignore_ascii_case(&'C')
    }
    pub fn staging_base_dir(&self) -> PathBuf {
        if self.is_system_c() {
            std::env::temp_dir()
        } else {
            self.root.join(FALLBACK_TEMP_FOLDER)
        }
    }
}

#[derive(Debug, Clone)]
pub struct StagingPlan {
    pub tier: StagingTier,
    pub drive_letter: char,
    pub base_dir: PathBuf,
    pub usable_bytes: u64,
    pub free_bytes: u64,
}

fn fmt_gb(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// 4-tier drive selection across all writable local fixed drives:
/// - Tier 1: C: first if `usable >= total_bytes`; else largest-free other drive fitting `total_bytes`.
/// - Tier 2: C: first if `usable >= largest_file_bytes`; else largest-free other drive fitting `largest_file_bytes`.
/// - Tier 3: largest-free drive where `free_bytes >= largest_file_bytes` (1-by-1 low-space mode).
/// - Tier 4: error before starting with exact GB needed.
pub fn select_staging_plan_from_drives(
    drives: &[DriveCandidate],
    total_bytes: u64,
    largest_file_bytes: u64,
) -> Result<StagingPlan, String> {
    if drives.is_empty() {
        return Err("No writable local fixed drives found for staging.".into());
    }

    // Helper: prefer C: if predicate holds, otherwise pick matching drive with MOST free space.
    let pick = |pred: &dyn Fn(&DriveCandidate) -> bool| -> Option<&DriveCandidate> {
        if let Some(c) = drives.iter().find(|d| d.is_system_c() && pred(d)) {
            return Some(c);
        }
        drives
            .iter()
            .filter(|d| pred(d))
            .max_by_key(|d| d.free_bytes)
    };

    if let Some(d) = pick(&|d| d.usable_bytes() >= total_bytes) {
        return Ok(StagingPlan {
            tier: StagingTier::Tier1WholeFolder,
            drive_letter: d.letter,
            base_dir: d.staging_base_dir(),
            usable_bytes: d.usable_bytes(),
            free_bytes: d.free_bytes,
        });
    }

    if let Some(d) = pick(&|d| d.usable_bytes() >= largest_file_bytes) {
        return Ok(StagingPlan {
            tier: StagingTier::Tier2MaximizedBatch,
            drive_letter: d.letter,
            base_dir: d.staging_base_dir(),
            usable_bytes: d.usable_bytes(),
            free_bytes: d.free_bytes,
        });
    }

    if let Some(d) = pick(&|d| d.free_bytes >= largest_file_bytes) {
        return Ok(StagingPlan {
            tier: StagingTier::Tier3SingleFileLowSpace,
            drive_letter: d.letter,
            base_dir: d.staging_base_dir(),
            usable_bytes: d.usable_bytes(),
            free_bytes: d.free_bytes,
        });
    }

    let best_free = drives.iter().map(|d| d.free_bytes).max().unwrap_or(0);
    Err(format!(
        "Not enough free space on any local fixed drive to stage even the largest file (needs {}, best available free space is {}).",
        fmt_gb(largest_file_bytes),
        fmt_gb(best_free)
    ))
}

#[derive(Debug, Clone)]
pub struct PendingShellItem {
    pub token: String,
    #[allow(dead_code)]
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub enum PickedFolder {
    Local(PathBuf),
    /// Staged from MTP / virtual shell into a temp folder.
    /// `path` is the actual named subfolder inside `temp_root` (so `folder_name` is preserved).
    StagedTemp { path: PathBuf, _temp_root: PathBuf },
}

impl PickedFolder {
    pub fn path(&self) -> &Path {
        match self {
            Self::Local(p) => p,
            Self::StagedTemp { path, .. } => path,
        }
    }
}

struct StoredPidl {
    /// Combined absolute ITEMIDLIST raw bytes.
    pidl_bytes: Vec<u8>,
    name: String,
    is_dir: bool,
}

static PENDING_DROPS: OnceLock<Mutex<HashMap<String, StoredPidl>>> = OnceLock::new();

fn pending_map() -> &'static Mutex<HashMap<String, StoredPidl>> {
    PENDING_DROPS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Remove a temp folder created by `stage_shell_item` if `path` belongs to `drive_vault_mtp_*`
/// (supports both `%TEMP%\drive_vault_mtp_*` on `C:` and `<Drive>:\.drive_vault_temp\drive_vault_mtp_*`).
pub fn cleanup_if_mtp_temp(path: &Path) {
    let temp_base = std::env::temp_dir();
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
            let name_s = name.to_string_lossy();
            let parent_name = parent
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if name_s.starts_with(TEMP_DIR_PREFIX)
                && (parent == temp_base || parent_name == FALLBACK_TEMP_FOLDER)
            {
                let _ = std::fs::remove_dir_all(p);
                crate::logger::log("MTP", &format!("Cleaned up staged temp dir '{}'", p.display()));
                return;
            }
        }
        cur = p.parent();
    }
}

/// Best-effort cleanup of stale temp folders from previous interrupted runs.
/// Skips any temp folder referenced by ANY user's unfinished resume queue (`protected_sources`).
pub fn cleanup_stale_temp_dirs(protected_sources: &[String]) {
    let mut bases = vec![std::env::temp_dir()];
    #[cfg(target_os = "windows")]
    for d in imp::list_fixed_drive_roots() {
        let fb = d.join(FALLBACK_TEMP_FOLDER);
        if fb.exists() {
            bases.push(fb);
        }
    }
    let protected_lower: Vec<String> = protected_sources.iter().map(|s| s.to_lowercase()).collect();
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(2 * 3600));
    for temp_base in bases {
        let Ok(entries) = std::fs::read_dir(&temp_base) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(TEMP_DIR_PREFIX) {
                continue;
            }
            let name_lower = name.to_lowercase();
            if protected_lower.iter().any(|p| p.contains(&name_lower)) {
                crate::logger::log(
                    "MTP",
                    &format!("Keeping staged temp dir '{}' for unfinished resume job", entry.path().display()),
                );
                continue;
            }
            let is_old = match (entry.metadata().and_then(|m| m.modified()).ok(), cutoff) {
                (Some(mod_time), Some(limit)) => mod_time < limit,
                _ => false,
            };
            if is_old {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

pub fn is_mtp_token(s: &str) -> bool {
    s.starts_with(MTP_TOKEN_PREFIX)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::ffi::OsString;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;

    use windows::core::{w, PWSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, S_FALSE, S_OK};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IDataObject, IStream,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, DVASPECT_CONTENT, FORMATETC,
        STATFLAG_NONAME, STATSTG, TYMED_HGLOBAL,
    };
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::Win32::System::SystemServices::{SFGAO_FLAGS, SFGAO_FOLDER};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, BHID_Stream, FileOpenDialog, IEnumShellItems, IFileOpenDialog, ILCombine,
        ILFree, IShellItem, SHCreateItemFromIDList, FOS_PICKFOLDERS,
        SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
    };

    const DRIVE_FIXED: u32 = 3;

    extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    pub fn list_fixed_drive_roots() -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26u32 {
            if (mask & (1 << i)) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root_str = format!("{letter}:\\");
            let root_w: Vec<u16> = root_str.encode_utf16().chain(std::iter::once(0)).collect();
            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype == DRIVE_FIXED {
                out.push(PathBuf::from(root_str));
            }
        }
        out
    }

    fn list_writable_fixed_drives() -> Vec<DriveCandidate> {
        let mut out = Vec::new();
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26u32 {
            if (mask & (1 << i)) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root_str = format!("{letter}:\\");
            let root_w: Vec<u16> = root_str.encode_utf16().chain(std::iter::once(0)).collect();
            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype != DRIVE_FIXED {
                continue;
            }
            let mut free_avail = 0u64;
            let mut total_b = 0u64;
            let mut total_free = 0u64;
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    root_w.as_ptr(),
                    &mut free_avail,
                    &mut total_b,
                    &mut total_free,
                )
            };
            if ok == 0 {
                continue;
            }
            let cand = DriveCandidate {
                letter,
                root: PathBuf::from(&root_str),
                free_bytes: free_avail,
            };
            // Verify drive is actually writable before selecting it
            let base = cand.staging_base_dir();
            if fs::create_dir_all(&base).is_ok() {
                let probe = base.join(".dv_write_probe");
                if fs::write(&probe, b"ok").is_ok() {
                    let _ = fs::remove_file(&probe);
                    out.push(cand);
                }
            }
        }
        out
    }

    unsafe fn get_item_parsing_path(item: &IShellItem) -> Option<String> {
        let pw = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING).ok()?;
        let s = pwstr_to_string(pw);
        if s.is_empty() { None } else { Some(s) }
    }

    use crate::logger::log;

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init_sta() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let should_uninit = hr == S_OK || hr == S_FALSE;
            Self { should_uninit }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn format_mb(bytes: u64) -> String {
        let mb = bytes as f64 / (1024.0 * 1024.0);
        if mb >= 1024.0 {
            format!("{:.2} GB", mb / 1024.0)
        } else {
            format!("{:.1} MB", mb)
        }
    }

    fn sanitize_filename(name: &str) -> String {
        let cleaned: String = name
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        let trimmed = cleaned.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            "item".to_string()
        } else {
            trimmed.to_string()
        }
    }

    unsafe fn pwstr_to_string(ptr: PWSTR) -> String {
        if ptr.0.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *ptr.0.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr.0, len);
        let s = OsString::from_wide(slice).to_string_lossy().to_string();
        CoTaskMemFree(Some(ptr.0 as *const _));
        s
    }

    unsafe fn get_item_display_name(item: &IShellItem) -> String {
        if let Ok(pw) = item.GetDisplayName(SIGDN_NORMALDISPLAY) {
            let s = pwstr_to_string(pw);
            if !s.is_empty() {
                return s;
            }
        }
        String::from("Folder")
    }

    unsafe fn get_item_fs_path(item: &IShellItem) -> Option<PathBuf> {
        let pw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = pwstr_to_string(pw);
        if s.is_empty() {
            None
        } else {
            let pb = PathBuf::from(s);
            if pb.exists() {
                Some(pb)
            } else {
                None
            }
        }
    }

    unsafe fn is_item_folder(item: &IShellItem) -> bool {
        let attrs = item.GetAttributes(SFGAO_FLAGS(SFGAO_FOLDER.0));
        match attrs {
            Ok(a) => (a.0 & SFGAO_FOLDER.0) != 0,
            Err(_) => false,
        }
    }

    /// Calculate byte length of an ITEMIDLIST (sum of `cb` fields + 2-byte terminator).
    unsafe fn pidl_byte_len(pidl: *const ITEMIDLIST) -> usize {
        if pidl.is_null() {
            return 0;
        }
        let mut p = pidl as *const u8;
        let mut total = 0usize;
        loop {
            let cb = u16::from_le_bytes([*p, *p.add(1)]) as usize;
            total += 2;
            if cb == 0 {
                break;
            }
            if cb < 2 || total > 65536 {
                break;
            }
            total += cb - 2;
            p = p.add(cb);
        }
        total
    }

    fn copy_shell_stream_to_file(
        item: &IShellItem,
        dest_file: &Path,
        progress: &ProgressTracker,
        files_done: usize,
        total_bytes: &mut u64,
        label: &str,
    ) -> Result<(), String> {
        let stream: IStream = unsafe {
            item.BindToHandler(None, &BHID_Stream)
                .map_err(|e| format!("Cannot open stream for '{label}': {}", e.message()))?
        };

        if let Some(parent) = dest_file.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create temp folder: {e}"))?;
        }

        let mut out = File::create(dest_file)
            .map_err(|e| format!("Failed to create temp file '{}': {e}", dest_file.display()))?;

        let mut buf = vec![0u8; 256 * 1024]; // 256 KB buffer for fast USB/MTP transfer
        let mut file_bytes = 0u64;
        let mut last_report = std::time::Instant::now();

        loop {
            if progress.is_cancelled() {
                drop(out);
                let _ = fs::remove_file(dest_file);
                return Err(crate::supabase::CANCELLED_ERR.to_string());
            }
            let mut read = 0u32;
            let hr = unsafe {
                stream.Read(
                    buf.as_mut_ptr() as *mut _,
                    buf.len() as u32,
                    Some(&mut read),
                )
            };
            if read > 0 {
                out.write_all(&buf[..read as usize])
                    .map_err(|e| format!("Failed writing temp file '{label}': {e}"))?;
                file_bytes += read as u64;
                *total_bytes += read as u64;
                if last_report.elapsed().as_millis() >= 180 {
                    progress.step(
                        0,
                        0,
                        format!(
                            "Copying from device: {label} ({}, {} total, {files_done} file(s) done)",
                            format_mb(file_bytes),
                            format_mb(*total_bytes)
                        ),
                    );
                    last_report = std::time::Instant::now();
                }
            }
            if hr.is_err() {
                drop(out);
                let _ = fs::remove_file(dest_file);
                return Err(format!(
                    "Device disconnected while copying '{label}' (code 0x{:08X}). Partial temp file removed — please plug the same phone back in to resume.",
                    hr.0 as u32
                ));
            }
            if hr == S_FALSE || read == 0 {
                break;
            }
        }
        let _ = out.flush();
        Ok(())
    }

    fn stage_folder_recursive(
        item: &IShellItem,
        dest_dir: &Path,
        progress: &ProgressTracker,
        files_done: &mut usize,
        total_bytes: &mut u64,
        failed: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 16 {
            return Ok(());
        }
        fs::create_dir_all(dest_dir)
            .map_err(|e| format!("Failed creating staging dir '{}': {e}", dest_dir.display()))?;

        let enumerator: IEnumShellItems = unsafe {
            item.BindToHandler(None, &BHID_EnumItems)
                .map_err(|e| format!("Cannot read folder contents from device: {}", e.message()))?
        };

        loop {
            if progress.is_cancelled() {
                return Err(crate::supabase::CANCELLED_ERR.to_string());
            }
            let mut fetched = 0u32;
            let mut arr: [Option<IShellItem>; 1] = [None];
            let hr = unsafe { enumerator.Next(&mut arr, Some(&mut fetched)) };
            if hr.is_err() || fetched == 0 {
                break;
            }
            let Some(child) = arr[0].take() else {
                break;
            };
            let raw_name = unsafe { get_item_display_name(&child) };
            let safe_name = sanitize_filename(&raw_name);
            let target = dest_dir.join(&safe_name);

            if unsafe { is_item_folder(&child) } {
                if let Err(e) = stage_folder_recursive(
                    &child,
                    &target,
                    progress,
                    files_done,
                    total_bytes,
                    failed,
                    depth + 1,
                ) {
                    if e == crate::supabase::CANCELLED_ERR {
                        return Err(e);
                    }
                    failed.push(format!("{safe_name} ({e})"));
                    log("MTP", &format!("Subfolder '{safe_name}' error: {e}"));
                }
            } else {
                // Fast-path: if child happens to have a local fs path, copy directly
                if let Some(fs_p) = unsafe { get_item_fs_path(&child) } {
                    match fs::copy(&fs_p, &target) {
                        Ok(sz) => {
                            *files_done += 1;
                            *total_bytes += sz;
                        }
                        Err(e) => {
                            failed.push(format!("{safe_name} ({e})"));
                        }
                    }
                } else {
                    match copy_shell_stream_to_file(
                        &child,
                        &target,
                        progress,
                        *files_done,
                        total_bytes,
                        &safe_name,
                    ) {
                        Ok(()) => {
                            *files_done += 1;
                            progress.step(
                                0,
                                0,
                                format!(
                                    "Copied from device: {} file(s) ({})",
                                    *files_done,
                                    format_mb(*total_bytes)
                                ),
                            );
                        }
                        Err(e) if e == crate::supabase::CANCELLED_ERR => {
                            return Err(e);
                        }
                        Err(e) => {
                            failed.push(format!("{safe_name} ({e})"));
                            log("MTP", &format!("File '{safe_name}' copy error: {e}"));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn get_item_size_bytes(item: &IShellItem) -> u64 {
        if let Some(fs_p) = unsafe { get_item_fs_path(item) } {
            return fs::metadata(&fs_p).map(|m| m.len()).unwrap_or(0);
        }
        let Ok(stream) = (unsafe { item.BindToHandler::<_, IStream>(None, &BHID_Stream) }) else {
            return 0;
        };
        let mut stg = STATSTG::default();
        if unsafe { stream.Stat(&mut stg, STATFLAG_NONAME) }.is_ok() {
            stg.cbSize
        } else {
            0
        }
    }

    fn prescan_shell_item(
        item: &IShellItem,
        total_bytes: &mut u64,
        largest_file_bytes: &mut u64,
        file_count: &mut usize,
        depth: usize,
        progress: &ProgressTracker,
    ) {
        if depth > 16 || progress.is_cancelled() {
            return;
        }
        if !unsafe { is_item_folder(item) } {
            let sz = get_item_size_bytes(item);
            *total_bytes = total_bytes.saturating_add(sz);
            if sz > *largest_file_bytes {
                *largest_file_bytes = sz;
            }
            *file_count += 1;
            return;
        }
        let Ok(enumerator) =
            (unsafe { item.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) })
        else {
            return;
        };
        loop {
            if progress.is_cancelled() {
                break;
            }
            let mut fetched = 0u32;
            let mut arr: [Option<IShellItem>; 1] = [None];
            let hr = unsafe { enumerator.Next(&mut arr, Some(&mut fetched)) };
            if hr.is_err() || fetched == 0 {
                break;
            }
            let Some(child) = arr[0].take() else {
                break;
            };
            prescan_shell_item(
                &child,
                total_bytes,
                largest_file_bytes,
                file_count,
                depth + 1,
                progress,
            );
            if (*file_count).is_multiple_of(20) && *file_count > 0 {
                progress.step(
                    0,
                    0,
                    format!(
                        "Scanning device folder... {} file(s) ({})",
                        *file_count,
                        format_mb(*total_bytes)
                    ),
                );
            }
        }
    }

    fn stage_shell_item(
        item: &IShellItem,
        progress: &ProgressTracker,
    ) -> Result<PickedFolder, String> {
        let name = sanitize_filename(&unsafe { get_item_display_name(item) });
        let device_id = unsafe { get_item_parsing_path(item) }.unwrap_or_default();

        progress.start(
            "inspect",
            format!("Copying '{name}' from device..."),
            0,
        );
        progress.step(0, 0, "Scanning folder size & picking best staging drive...");

        let mut scan_total = 0u64;
        let mut scan_largest = 0u64;
        let mut scan_count = 0usize;
        prescan_shell_item(
            item,
            &mut scan_total,
            &mut scan_largest,
            &mut scan_count,
            0,
            progress,
        );
        if progress.is_cancelled() {
            progress.finish();
            return Err(crate::supabase::CANCELLED_ERR.to_string());
        }

        let drives = list_writable_fixed_drives();
        let plan = match select_staging_plan_from_drives(&drives, scan_total, scan_largest) {
            Ok(p) => p,
            Err(e) => {
                progress.finish();
                return Err(e);
            }
        };

        let temp_root = plan
            .base_dir
            .join(format!("{TEMP_DIR_PREFIX}{}", uuid::Uuid::new_v4()));
        let staged_path = temp_root.join(&name);

        let tier_label = match plan.tier {
            StagingTier::Tier1WholeFolder => format!(
                "Tier 1 (whole folder, {}) on {}:\\ — keep phone plugged in until staging finishes",
                fmt_gb(scan_total),
                plan.drive_letter
            ),
            StagingTier::Tier2MaximizedBatch => format!(
                "Tier 2 (low space — batch up to {}) on {}:\\ — keep phone plugged in until upload finishes",
                fmt_gb(plan.usable_bytes),
                plan.drive_letter
            ),
            StagingTier::Tier3SingleFileLowSpace => format!(
                "Tier 3 (very low space — 1-by-1 mode, largest {}) on {}:\\ — keep phone plugged in until finished",
                fmt_gb(scan_largest),
                plan.drive_letter
            ),
        };
        progress.step(0, 0, &tier_label);
        log(
            "MTP",
            &format!(
                "Staging virtual folder '{name}' ({scan_count} files, total={}, largest={}, device_id='{device_id}') into '{}' [tier={:?}, drive={}:, free={}]",
                fmt_gb(scan_total),
                fmt_gb(scan_largest),
                staged_path.display(),
                plan.tier,
                plan.drive_letter,
                fmt_gb(plan.free_bytes)
            ),
        );

        struct FinishGuard<'a>(&'a ProgressTracker);
        impl Drop for FinishGuard<'_> {
            fn drop(&mut self) {
                self.0.finish();
            }
        }
        let _finish_guard = FinishGuard(progress);

        let mut files_done = 0usize;
        let mut total_bytes = 0u64;
        let mut failed = Vec::new();

        if unsafe { is_item_folder(item) } {
            if let Err(e) = stage_folder_recursive(
                item,
                &staged_path,
                progress,
                &mut files_done,
                &mut total_bytes,
                &mut failed,
                0,
            ) {
                let _ = fs::remove_dir_all(&temp_root);
                return Err(e);
            }
        } else {
            fs::create_dir_all(&temp_root).map_err(|e| format!("Failed creating temp dir: {e}"))?;
            copy_shell_stream_to_file(
                item,
                &staged_path,
                progress,
                files_done,
                &mut total_bytes,
                &name,
            )?;
            files_done = 1;
        }

        log(
            "MTP",
            &format!(
                "Staged '{name}': {files_done} file(s), {} total, {} failed",
                format_mb(total_bytes),
                failed.len()
            ),
        );

        if files_done == 0 && !failed.is_empty() {
            let _ = fs::remove_dir_all(&temp_root);
            return Err(format!(
                "Could not read files from device folder '{name}': {}",
                failed.into_iter().take(3).collect::<Vec<_>>().join("; ")
            ));
        }

        Ok(PickedFolder::StagedTemp {
            path: staged_path,
            _temp_root: temp_root,
        })
    }

    /// Open a Windows `IFileOpenDialog` folder picker that supports BOTH local disk folders
    /// AND MTP / Android phone virtual folders.
    pub fn pick_folder_any(
        title: &str,
        progress: &ProgressTracker,
    ) -> Result<Option<PickedFolder>, String> {
        let _com = ComGuard::init_sta();

        let dialog: IFileOpenDialog = unsafe {
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("Failed to open Windows folder dialog: {}", e.message()))?
        };

        unsafe {
            let opts = dialog.GetOptions().unwrap_or_default();
            let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS);
            let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = dialog.SetTitle(PWSTR(title_w.as_ptr() as *mut _));
        }

        let show_res = unsafe { dialog.Show(HWND::default()) };
        if let Err(e) = show_res {
            if e.code().0 == ERROR_CANCELLED.to_hresult().0 {
                return Ok(None);
            }
            return Err(format!("Folder dialog error: {} (0x{:08X})", e.message(), e.code().0 as u32));
        }

        let item: IShellItem = unsafe {
            dialog
                .GetResult()
                .map_err(|e| format!("Could not read selected folder: {}", e.message()))?
        };

        if let Some(local_path) = unsafe { get_item_fs_path(&item) } {
            log("UPLOAD", &format!("pick_folder_any: local path '{}'", local_path.display()));
            return Ok(Some(PickedFolder::Local(local_path)));
        }

        let disp = unsafe { get_item_display_name(&item) };
        log(
            "MTP",
            &format!("pick_folder_any: non-filesystem shell item '{disp}', staging via IShellItem"),
        );
        let staged = stage_shell_item(&item, progress)?;
        Ok(Some(staged))
    }

    /// Inspect `IDataObject` for `Shell IDList Array` (CIDA) used by MTP / Android phone drags.
    /// If `store` is true, raw combined PIDLs are saved in `PENDING_DROPS` and `mtp://<uuid>` tokens
    /// are returned so `Drop` returns immediately while staging runs in the upload endpoint with live progress.
    pub unsafe fn extract_shell_idlist_items(
        data_obj: &IDataObject,
        store: bool,
    ) -> Result<Vec<PendingShellItem>, String> {
        let cf_idlist = RegisterClipboardFormatW(w!("Shell IDList Array"));
        if cf_idlist == 0 {
            return Err("RegisterClipboardFormatW(Shell IDList Array) failed".into());
        }

        let fmt = FORMATETC {
            cfFormat: cf_idlist as u16,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };

        let mut medium = data_obj
            .GetData(&fmt)
            .map_err(|e| format!("GetData(Shell IDList Array) failed: {} (0x{:08X})", e.message(), e.code().0 as u32))?;

        let hglobal = medium.u.hGlobal;
        let ptr_raw = GlobalLock(hglobal) as *const u8;
        let total_size = GlobalSize(hglobal);
        if ptr_raw.is_null() || total_size < 8 {
            ReleaseStgMedium(&mut medium);
            return Err("Shell IDList Array buffer is empty".into());
        }

        let cidl = u32::from_le_bytes([*ptr_raw, *ptr_raw.add(1), *ptr_raw.add(2), *ptr_raw.add(3)]) as usize;
        if cidl == 0 || (cidl + 2) * 4 > total_size {
            let _ = GlobalUnlock(hglobal);
            ReleaseStgMedium(&mut medium);
            return Err(format!("Invalid CIDA count={cidl} size={total_size}"));
        }

        let parent_off = u32::from_le_bytes([
            *ptr_raw.add(4),
            *ptr_raw.add(5),
            *ptr_raw.add(6),
            *ptr_raw.add(7),
        ]) as usize;
        if parent_off >= total_size {
            let _ = GlobalUnlock(hglobal);
            ReleaseStgMedium(&mut medium);
            return Err("Invalid CIDA parent offset".into());
        }
        let parent_pidl = ptr_raw.add(parent_off) as *const ITEMIDLIST;

        let mut items = Vec::with_capacity(cidl);
        for i in 0..cidl {
            let off_pos = (2 + i) * 4;
            let child_off = u32::from_le_bytes([
                *ptr_raw.add(off_pos),
                *ptr_raw.add(off_pos + 1),
                *ptr_raw.add(off_pos + 2),
                *ptr_raw.add(off_pos + 3),
            ]) as usize;
            if child_off >= total_size {
                continue;
            }
            let child_pidl = ptr_raw.add(child_off) as *const ITEMIDLIST;
            let full_pidl = ILCombine(Some(parent_pidl), Some(child_pidl));
            if full_pidl.is_null() {
                continue;
            }

            let mut name = String::from("Device Folder");
            let mut is_dir = true;
            if let Ok(sh_item) = SHCreateItemFromIDList::<IShellItem>(full_pidl) {
                name = get_item_display_name(&sh_item);
                is_dir = is_item_folder(&sh_item);
            }

            let token = if store {
                let byte_len = pidl_byte_len(full_pidl);
                let raw_bytes = std::slice::from_raw_parts(full_pidl as *const u8, byte_len).to_vec();
                let id = uuid::Uuid::new_v4().to_string();
                let tok = format!("{MTP_TOKEN_PREFIX}{id}");
                pending_map().lock().unwrap().insert(
                    tok.clone(),
                    StoredPidl {
                        pidl_bytes: raw_bytes,
                        name: name.clone(),
                        is_dir,
                    },
                );
                tok
            } else {
                format!("{MTP_TOKEN_PREFIX}preview-{i}")
            };

            ILFree(Some(full_pidl));
            items.push(PendingShellItem {
                token,
                name,
                is_dir,
            });
        }

        let _ = GlobalUnlock(hglobal);
        ReleaseStgMedium(&mut medium);

        if items.is_empty() {
            Err("No valid items in Shell IDList Array".into())
        } else {
            Ok(items)
        }
    }

    /// Consume a pending `mtp://<uuid>` drop token and stage its contents into a temp folder.
    pub fn stage_pending_token(
        token: &str,
        progress: &ProgressTracker,
    ) -> Result<PickedFolder, String> {
        let _com = ComGuard::init_sta();

        let stored = pending_map()
            .lock()
            .unwrap()
            .remove(token)
            .ok_or_else(|| "Device drop item expired. Please drag and drop it again.".to_string())?;

        log(
            "MTP",
            &format!(
                "stage_pending_token: name='{}' is_dir={} pidl_bytes={}",
                stored.name,
                stored.is_dir,
                stored.pidl_bytes.len()
            ),
        );

        let pidl = stored.pidl_bytes.as_ptr() as *const ITEMIDLIST;
        let item: IShellItem = unsafe {
            SHCreateItemFromIDList(pidl)
                .map_err(|e| format!("Could not access '{}' on device: {}", stored.name, e.message()))?
        };

        if let Some(fs_p) = unsafe { get_item_fs_path(&item) } {
            return Ok(PickedFolder::Local(fs_p));
        }

        stage_shell_item(&item, progress)
    }
}

#[cfg(target_os = "windows")]
pub use imp::{extract_shell_idlist_items, pick_folder_any, stage_pending_token};

#[cfg(not(target_os = "windows"))]
pub fn pick_folder_any(
    title: &str,
    _progress: &ProgressTracker,
) -> Result<Option<PickedFolder>, String> {
    Ok(rfd::FileDialog::new()
        .set_title(title)
        .pick_folder()
        .map(PickedFolder::Local))
}

#[cfg(not(target_os = "windows"))]
pub fn stage_pending_token(
    _token: &str,
    _progress: &ProgressTracker,
) -> Result<PickedFolder, String> {
    Err("Direct device staging is only supported on Windows.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;

    fn mk_drive(letter: char, free_gb: u64) -> DriveCandidate {
        DriveCandidate {
            letter,
            root: PathBuf::from(format!("{letter}:\\")),
            free_bytes: free_gb * GB,
        }
    }

    #[test]
    fn four_tier_drive_selector_prefers_c_then_largest_fallback_drive() {
        let drives = vec![mk_drive('C', 10), mk_drive('D', 50), mk_drive('E', 20)];

        // Tier 1: C fits whole folder (5 GB + 1.5 GB buffer <= 10 GB) -> picks C
        let p1 = select_staging_plan_from_drives(&drives, 5 * GB, 2 * GB).unwrap();
        assert_eq!(p1.tier, StagingTier::Tier1WholeFolder);
        assert_eq!(p1.drive_letter, 'C');

        // Tier 1: C does NOT fit 12 GB, D & E do -> picks D (largest free space)
        let p2 = select_staging_plan_from_drives(&drives, 12 * GB, 2 * GB).unwrap();
        assert_eq!(p2.tier, StagingTier::Tier1WholeFolder);
        assert_eq!(p2.drive_letter, 'D');

        // Tier 2: NO drive fits 80 GB whole folder, C fits 2 GB largest file + buffer -> picks C
        let p3 = select_staging_plan_from_drives(&drives, 80 * GB, 2 * GB).unwrap();
        assert_eq!(p3.tier, StagingTier::Tier2MaximizedBatch);
        assert_eq!(p3.drive_letter, 'C');

        // Tier 3: Tight drives — only 1.8 GB free on C, 2.0 GB free on D, largest file is 1.9 GB
        let tight = vec![mk_drive('C', 1), mk_drive('D', 2)];
        let p4 = select_staging_plan_from_drives(&tight, 10 * GB, 1_900_000_000).unwrap();
        assert_eq!(p4.tier, StagingTier::Tier3SingleFileLowSpace);
        assert_eq!(p4.drive_letter, 'D');

        // Tier 4: Nothing fits largest file -> error before starting
        let err = select_staging_plan_from_drives(&tight, 10 * GB, 5 * GB).unwrap_err();
        assert!(err.contains("Not enough free space"));
    }
}
