//! Native Windows System Tray icon using `Shell_NotifyIconW` (zero extra crates).

#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ShowWindow,
    CancelAndExit,
    Exit,
}

#[cfg(target_os = "windows")]
mod imp {
    use super::TrayCommand;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Mutex, OnceLock};

    use windows::core::w;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
        NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DispatchMessageW, GetCursorPos, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
        SetForegroundWindow, TrackPopupMenu, TranslateMessage, GetMessageW, HICON, IDI_APPLICATION,
        MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
        WM_RBUTTONUP, WM_USER, WNDCLASSW,
    };

    const WM_TRAYICON: u32 = WM_USER + 42;
    const WM_TRAY_BALLOON: u32 = WM_USER + 43;
    const WM_TRAY_QUIT: u32 = WM_USER + 44;

    const CMD_SHOW: usize = 1001;
    const CMD_CANCEL_EXIT: usize = 1002;
    const CMD_EXIT: usize = 1003;

    const TRAY_UID: u32 = 1;

    static TRAY_CB: OnceLock<Mutex<Option<Box<dyn Fn(TrayCommand) + Send + 'static>>>> =
        OnceLock::new();

    struct BalloonMsg {
        title: String,
        body: String,
    }

    static BALLOON_SLOT: OnceLock<Mutex<Option<BalloonMsg>>> = OnceLock::new();

    fn copy_wide(dst: &mut [u16], text: &str) {
        dst.fill(0);
        let max = dst.len().saturating_sub(1);
        for (i, ch) in text.encode_utf16().take(max).enumerate() {
            dst[i] = ch;
        }
    }

    fn load_tray_icon(hinstance: HINSTANCE) -> HICON {
        // Resource ID 1 is embedded by desktop/assets/app.rc
        let res = unsafe { LoadIconW(hinstance, windows::core::PCWSTR(1 as *const u16)) };
        if let Ok(ic) = res {
            if !ic.0.is_null() {
                return ic;
            }
        }
        unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
    }

    fn make_nid(hwnd: HWND, hicon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: hicon,
            ..Default::default()
        };
        copy_wide(&mut nid.szTip, tip);
        nid
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONDBLCLK || mouse_msg == WM_LBUTTONUP {
                    if let Some(lock) = TRAY_CB.get() {
                        if let Ok(g) = lock.lock() {
                            if let Some(ref cb) = *g {
                                cb(TrayCommand::ShowWindow);
                            }
                        }
                    }
                    return LRESULT(0);
                }
                if mouse_msg == WM_RBUTTONUP {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    if let Ok(menu) = CreatePopupMenu() {
                        let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, w!("Open Drive Vault"));
                        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                        let _ = AppendMenuW(
                            menu,
                            MF_STRING,
                            CMD_CANCEL_EXIT,
                            w!("Cancel Upload && Exit"),
                        );
                        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, w!("Exit Drive Vault"));
                        let _ = SetForegroundWindow(hwnd);
                        let cmd = TrackPopupMenu(
                            menu,
                            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                            pt.x,
                            pt.y,
                            0,
                            hwnd,
                            None,
                        );
                        let _ = DestroyMenu(menu);
                        if let Some(lock) = TRAY_CB.get() {
                            if let Ok(g) = lock.lock() {
                                if let Some(ref cb) = *g {
                                    match cmd.0 as usize {
                                        CMD_SHOW => cb(TrayCommand::ShowWindow),
                                        CMD_CANCEL_EXIT => cb(TrayCommand::CancelAndExit),
                                        CMD_EXIT => cb(TrayCommand::Exit),
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TRAY_BALLOON => {
                if let Some(slot) = BALLOON_SLOT.get() {
                    if let Ok(mut g) = slot.lock() {
                        if let Some(b) = g.take() {
                            let hinst = GetModuleHandleW(None).unwrap_or_default().into();
                            let mut nid = make_nid(hwnd, load_tray_icon(hinst), "Drive Vault");
                            nid.uFlags |= NIF_INFO;
                            nid.dwInfoFlags = NIIF_INFO;
                            copy_wide(&mut nid.szInfoTitle, &b.title);
                            copy_wide(&mut nid.szInfo, &b.body);
                            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_TRAY_QUIT => {
                let nid = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: TRAY_UID,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_DESTROY => {
                let nid = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: TRAY_UID,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub struct SystemTray {
        hwnd_raw: isize,
    }

    impl SystemTray {
        pub fn start(callback: impl Fn(TrayCommand) + Send + 'static) -> Option<Self> {
            let lock = TRAY_CB.get_or_init(|| Mutex::new(None));
            *lock.lock().unwrap() = Some(Box::new(callback));
            let _ = BALLOON_SLOT.get_or_init(|| Mutex::new(None));

            let (tx, rx): (Sender<isize>, _) = mpsc::channel();
            std::thread::spawn(move || unsafe {
                let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
                let cls_name = w!("DriveVaultTrayClass");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: cls_name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let hwnd = match CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    cls_name,
                    w!("DriveVaultTray"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    hinst,
                    Some(std::ptr::null::<c_void>()),
                ) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = tx.send(0);
                        return;
                    }
                };

                let hicon = load_tray_icon(hinst);
                let nid = make_nid(hwnd, hicon, "Drive Vault — Running");
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);

                let _ = tx.send(hwnd.0 as isize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).into() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });

            let hwnd_raw = rx.recv().ok()?;
            if hwnd_raw == 0 {
                None
            } else {
                Some(Self { hwnd_raw })
            }
        }

        pub fn show_balloon(&self, title: &str, body: &str) {
            if let Some(slot) = BALLOON_SLOT.get() {
                if let Ok(mut g) = slot.lock() {
                    *g = Some(BalloonMsg {
                        title: title.to_string(),
                        body: body.to_string(),
                    });
                }
                let hwnd = HWND(self.hwnd_raw as *mut c_void);
                let _ = unsafe { PostMessageW(hwnd, WM_TRAY_BALLOON, WPARAM(0), LPARAM(0)) };
            }
        }

        pub fn remove(&self) {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            let _ = unsafe { PostMessageW(hwnd, WM_TRAY_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }

    impl Drop for SystemTray {
        fn drop(&mut self) {
            self.remove();
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::SystemTray;

#[cfg(not(target_os = "windows"))]
pub struct SystemTray;

#[cfg(not(target_os = "windows"))]
impl SystemTray {
    pub fn start(_callback: impl Fn(TrayCommand) + Send + 'static) -> Option<Self> {
        Some(Self)
    }
    pub fn show_balloon(&self, _title: &str, _body: &str) {}
    pub fn remove(&self) {}
}
