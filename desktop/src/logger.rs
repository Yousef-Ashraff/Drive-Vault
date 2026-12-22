use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MB cap

struct LoggerState {
    path: PathBuf,
}

static LOGGER: OnceLock<Mutex<LoggerState>> = OnceLock::new();

pub fn init(app_data_dir: &Path) {
    let _ = fs::create_dir_all(app_data_dir);
    let path = app_data_dir.join("drive_vault.log");
    let _ = LOGGER.set(Mutex::new(LoggerState { path }));
    log("SYSTEM", "=== Drive Vault started ===");
}

pub fn log_path() -> Option<PathBuf> {
    LOGGER.get().and_then(|m| m.lock().ok().map(|s| s.path.clone()))
}

pub fn log(tag: &str, message: &str) {
    let Some(mutex) = LOGGER.get() else {
        return;
    };
    let Ok(state) = mutex.lock() else {
        return;
    };

    // Rotate if oversized
    if let Ok(meta) = fs::metadata(&state.path) {
        if meta.len() > MAX_LOG_BYTES {
            let backup = state.path.with_extension("log.old");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&state.path, &backup);
        }
    }

    let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    // Sanitize newlines so each entry stays readable
    let clean = message.replace('\r', " ").replace('\n', " | ");
    let line = format!("[{ts}] [{tag}] {clean}\n");

    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&state.path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}
