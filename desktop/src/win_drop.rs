#[cfg(target_os = "windows")]
mod imp {
    use std::cell::UnsafeCell;
    use std::ffi::OsString;
    use std::os::raw::c_void;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr;
    use std::rc::Rc;

    use windows::core::{implement, w};
    use windows::Win32::Foundation::{
        BOOL, CloseHandle, HANDLE, HWND, LPARAM, POINT, POINTL,
    };
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Com::{
        IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL,
    };
    use windows::Win32::System::Ole::{
        IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium,
        RevokeDragDrop, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
        DROPEFFECT_NONE,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenProcessToken,
    };
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetClassNameW, GetPropW, GetWindowThreadProcessId, SetPropW,
    };

    use crate::logger::log;
    use crate::win_shell;

    #[derive(Debug, Clone)]
    pub struct DropItem {
        pub path: String,
        pub is_dir: bool,
    }

    #[derive(Debug)]
    pub enum NativeDropEvent {
        Enter(Vec<DropItem>),
        Leave,
        Drop(Vec<DropItem>),
    }

    pub type DropCallback = Rc<dyn Fn(NativeDropEvent)>;

    pub struct NativeDropManager {
        parent: HWND,
        callback: DropCallback,
        targets: Vec<IDropTarget>,
        ole_initialized: bool,
    }

    impl NativeDropManager {
        pub fn new(parent_raw: isize, callback: impl Fn(NativeDropEvent) + 'static) -> Self {
            let parent = HWND(parent_raw as *mut c_void);
            let ole_res = unsafe { OleInitialize(None) };
            let ole_initialized = ole_res.is_ok();
            log(
                "DRAGDROP",
                &format!(
                    "NativeDropManager init parent_hwnd=0x{:X} elevated={} ole_init={:?}",
                    parent_raw,
                    is_process_elevated(),
                    ole_res
                ),
            );
            let mut mgr = Self {
                parent,
                callback: Rc::new(callback),
                targets: Vec::new(),
                ole_initialized,
            };
            mgr.ensure_registered("init");
            mgr
        }

        pub fn ensure_registered(&mut self, reason: &str) {
            if !self.ole_initialized {
                let ole_res = unsafe { OleInitialize(None) };
                self.ole_initialized = ole_res.is_ok();
                if !self.ole_initialized {
                    log(
                        "DRAGDROP",
                        &format!("OleInitialize retry ({reason}) failed: {:?}", ole_res),
                    );
                }
            }

            let mut hwnds = vec![self.parent];
            unsafe {
                let ptr = &mut hwnds as *mut Vec<HWND>;
                let _ = EnumChildWindows(self.parent, Some(enum_children_cb), LPARAM(ptr as isize));
            }

            let mut newly_attached = 0usize;
            for hwnd in hwnds {
                let prop = unsafe { GetPropW(hwnd, w!("DriveVaultDropTarget")) };
                if !prop.0.is_null() {
                    continue;
                }

                let cls = get_window_class(hwnd);
                let (pid, tid) = get_window_pid_tid(hwnd);
                let cur_pid = unsafe { GetCurrentProcessId() };
                let cur_tid = unsafe { GetCurrentThreadId() };

                // RegisterDragDrop only works on HWNDs created by the calling thread (in-process).
                // Cross-process WebView2 HWNDs (like Chrome_RenderWidgetHostHWND) will return an error;
                // we still try so the log shows exactly what WebView2 159 does.
                let target: IDropTarget =
                    VaultDropTarget::new(hwnd, self.callback.clone()).into();
                let revoke_res = unsafe { RevokeDragDrop(hwnd) };
                let reg_res = unsafe { RegisterDragDrop(hwnd, &target) };

                log(
                    "DRAGDROP",
                    &format!(
                        "attach[{reason}] hwnd=0x{:X} class='{cls}' pid={pid}(self={cur_pid}) tid={tid}(self={cur_tid}) revoke={:?} register={:?}",
                        hwnd.0 as isize,
                        revoke_res,
                        reg_res
                    ),
                );

                if reg_res.is_ok() {
                    let _ = unsafe {
                        SetPropW(hwnd, w!("DriveVaultDropTarget"), HANDLE(1isize as *mut c_void))
                    };
                    self.targets.push(target);
                    newly_attached += 1;
                }
            }

            if newly_attached > 0 {
                log(
                    "DRAGDROP",
                    &format!(
                        "ensure_registered[{reason}] newly_attached={newly_attached} total_targets={}",
                        self.targets.len()
                    ),
                );
            }
        }
    }

    unsafe extern "system" fn enum_children_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<HWND>);
        out.push(hwnd);
        BOOL(1)
    }

    fn get_window_class(hwnd: HWND) -> String {
        let mut buf = [0u16; 128];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len > 0 {
            OsString::from_wide(&buf[..len as usize])
                .to_string_lossy()
                .to_string()
        } else {
            String::from("?")
        }
    }

    fn get_window_pid_tid(hwnd: HWND) -> (u32, u32) {
        let mut pid = 0u32;
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        (pid, tid)
    }

    fn is_process_elevated() -> bool {
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut _ as *mut c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        }
    }

    #[implement(IDropTarget)]
    struct VaultDropTarget {
        hwnd: HWND,
        callback: DropCallback,
        cursor_effect: UnsafeCell<DROPEFFECT>,
        enter_is_valid: UnsafeCell<bool>,
    }

    impl VaultDropTarget {
        fn new(hwnd: HWND, callback: DropCallback) -> Self {
            Self {
                hwnd,
                callback,
                cursor_effect: UnsafeCell::new(DROPEFFECT_NONE),
                enter_is_valid: UnsafeCell::new(false),
            }
        }

        unsafe fn extract_items(
            data_obj: Option<&IDataObject>,
            store_virtual: bool,
        ) -> Result<Vec<DropItem>, String> {
            let Some(obj) = data_obj else {
                return Err("Null IDataObject".into());
            };
            let drop_format = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };

            if let Ok(mut medium) = obj.GetData(&drop_format) {
                let mut items = Vec::new();
                let hdrop = HDROP(medium.u.hGlobal.0 as _);
                if !hdrop.0.is_null() {
                    let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
                    for i in 0..count {
                        let char_count = DragQueryFileW(hdrop, i, None) as usize;
                        if char_count == 0 {
                            continue;
                        }
                        let mut buf = vec![0u16; char_count + 1];
                        let copied = DragQueryFileW(hdrop, i, Some(&mut buf));
                        if copied > 0 {
                            let os = OsString::from_wide(&buf[..copied as usize]);
                            let pb = PathBuf::from(os);
                            let is_dir = pb.is_dir();
                            items.push(DropItem {
                                path: pb.to_string_lossy().to_string(),
                                is_dir,
                            });
                        }
                    }
                }
                // Always release STGMEDIUM (NOT DragFinish, which corrupts Explorer's HGLOBAL).
                ReleaseStgMedium(&mut medium);
                if !items.is_empty() {
                    return Ok(items);
                }
            }

            // Fallback: MTP / Android phone / virtual shell items use "Shell IDList Array".
            match win_shell::extract_shell_idlist_items(obj, store_virtual) {
                Ok(shell_items) => Ok(shell_items
                    .into_iter()
                    .map(|it| DropItem {
                        path: it.token,
                        is_dir: it.is_dir,
                    })
                    .collect()),
                Err(e) => Err(format!("No CF_HDROP or Shell IDList Array ({e})")),
            }
        }

        fn choose_effect(allowed: DROPEFFECT) -> DROPEFFECT {
            if (allowed.0 & DROPEFFECT_COPY.0) != 0 {
                DROPEFFECT_COPY
            } else if (allowed.0 & DROPEFFECT_LINK.0) != 0 {
                DROPEFFECT_LINK
            } else if (allowed.0 & DROPEFFECT_MOVE.0) != 0 {
                DROPEFFECT_MOVE
            } else {
                DROPEFFECT_COPY
            }
        }
    }

    #[allow(non_snake_case)]
    impl IDropTarget_Impl for VaultDropTarget_Impl {
        fn DragEnter(
            &self,
            pDataObj: Option<&IDataObject>,
            _grfKeyState: MODIFIERKEYS_FLAGS,
            pt: &POINTL,
            pdwEffect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            let mut client_pt = POINT { x: pt.x, y: pt.y };
            let _ = unsafe { ScreenToClient(self.hwnd, &mut client_pt) };

            match unsafe { VaultDropTarget::extract_items(pDataObj, false) } {
                Ok(items) if !items.is_empty() => {
                    let allowed = if !pdwEffect.is_null() {
                        unsafe { *pdwEffect }
                    } else {
                        DROPEFFECT_COPY
                    };
                    let eff = VaultDropTarget::choose_effect(allowed);
                    unsafe {
                        *self.enter_is_valid.get() = true;
                        *self.cursor_effect.get() = eff;
                        if !pdwEffect.is_null() {
                            *pdwEffect = eff;
                        }
                    }
                    log(
                        "DRAGDROP",
                        &format!(
                            "DragEnter hwnd=0x{:X} count={} first='{}' is_dir={} effect={}",
                            self.hwnd.0 as isize,
                            items.len(),
                            items[0].path,
                            items[0].is_dir,
                            eff.0
                        ),
                    );
                    (self.callback)(NativeDropEvent::Enter(items));
                }
                Ok(_) => {
                    unsafe {
                        *self.enter_is_valid.get() = false;
                        *self.cursor_effect.get() = DROPEFFECT_NONE;
                        if !pdwEffect.is_null() {
                            *pdwEffect = DROPEFFECT_NONE;
                        }
                    }
                    log("DRAGDROP", "DragEnter received empty drop list");
                }
                Err(err) => {
                    unsafe {
                        *self.enter_is_valid.get() = false;
                        *self.cursor_effect.get() = DROPEFFECT_NONE;
                        if !pdwEffect.is_null() {
                            *pdwEffect = DROPEFFECT_NONE;
                        }
                    }
                    log("DRAGDROP", &format!("DragEnter rejected: {err}"));
                }
            }
            Ok(())
        }

        fn DragOver(
            &self,
            _grfKeyState: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdwEffect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            if !pdwEffect.is_null() {
                unsafe {
                    *pdwEffect = *self.cursor_effect.get();
                }
            }
            Ok(())
        }

        fn DragLeave(&self) -> windows::core::Result<()> {
            let was_valid = unsafe { *self.enter_is_valid.get() };
            unsafe {
                *self.enter_is_valid.get() = false;
                *self.cursor_effect.get() = DROPEFFECT_NONE;
            }
            if was_valid {
                log("DRAGDROP", &format!("DragLeave hwnd=0x{:X}", self.hwnd.0 as isize));
                (self.callback)(NativeDropEvent::Leave);
            }
            Ok(())
        }

        fn Drop(
            &self,
            pDataObj: Option<&IDataObject>,
            _grfKeyState: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdwEffect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            let eff = unsafe { *self.cursor_effect.get() };
            unsafe {
                *self.enter_is_valid.get() = false;
                *self.cursor_effect.get() = DROPEFFECT_NONE;
                if !pdwEffect.is_null() {
                    *pdwEffect = eff;
                }
            }
            match unsafe { VaultDropTarget::extract_items(pDataObj, true) } {
                Ok(items) if !items.is_empty() => {
                    log(
                        "DRAGDROP",
                        &format!(
                            "Drop hwnd=0x{:X} count={} first='{}' is_dir={}",
                            self.hwnd.0 as isize,
                            items.len(),
                            items[0].path,
                            items[0].is_dir
                        ),
                    );
                    (self.callback)(NativeDropEvent::Drop(items));
                }
                Ok(_) => {
                    log("DRAGDROP", "Drop received empty drop list");
                    (self.callback)(NativeDropEvent::Leave);
                }
                Err(err) => {
                    log("DRAGDROP", &format!("Drop failed: {err}"));
                    (self.callback)(NativeDropEvent::Leave);
                }
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{NativeDropEvent, NativeDropManager};
