use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize)]
pub struct ClipboardPathEntry {
    pub path: String,
    pub is_dir: bool,
}

#[cfg(windows)]
pub fn read_clipboard_paths() -> Vec<ClipboardPathEntry> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};

    const CF_HDROP: u32 = 15;
    let mut results = Vec::new();

    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP) == 0 {
            return results;
        }
        if OpenClipboard(null_mut()) == 0 {
            return results;
        }

        let handle = GetClipboardData(CF_HDROP);
        if !handle.is_null() {
            let hdrop = handle as HDROP;
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, null_mut(), 0);
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, null_mut(), 0);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; (len + 1) as usize];
                let copied = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1);
                if copied > 0 {
                    let os = OsString::from_wide(&buf[..copied as usize]);
                    let pb = PathBuf::from(os);
                    if pb.exists() {
                        let is_dir = pb.is_dir();
                        results.push(ClipboardPathEntry {
                            path: pb.to_string_lossy().to_string(),
                            is_dir,
                        });
                    }
                }
            }
        }

        CloseClipboard();
    }

    results
}

#[cfg(not(windows))]
pub fn read_clipboard_paths() -> Vec<ClipboardPathEntry> {
    Vec::new()
}
