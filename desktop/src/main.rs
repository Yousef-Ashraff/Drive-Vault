#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod access_control;
mod auth;
mod clipboard;
mod logger;
mod metadata;
mod progress;
mod search;
mod server;
mod storage;
mod supabase;
mod undo;
mod upload_queue;
mod win_drop;
mod win_shell;
mod win_tray;

use serde::Serialize;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
#[cfg(target_os = "windows")]
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{Icon, WindowBuilder};
use wry::{WebContext, WebViewBuilder};

const APP_ICON_RGBA_64: &[u8] = include_bytes!("../assets/app_icon_64.rgba");

fn load_app_icon() -> Option<Icon> {
    Icon::from_rgba(APP_ICON_RGBA_64.to_vec(), 64, 64).ok()
}

use crate::access_control::AccessControlManager;
use crate::auth::AuthManager;
use crate::metadata::MetadataStore;
use crate::progress::{ProgressTracker, TaskManager};
use crate::search::HistoryManager;
use crate::server::{start_local_server, AppState};
use crate::supabase::{load_supabase_config, SupabaseBackend};
use crate::undo::UndoManager;
use crate::upload_queue::UploadQueueManager;

#[derive(Debug, Clone, Serialize)]
struct DroppedEntry {
    path: String,
    is_dir: bool,
}

#[derive(Debug)]
enum UserEvent {
    DragEnter(Vec<DroppedEntry>),
    DragLeave,
    Drop(Vec<DroppedEntry>),
    #[cfg(target_os = "windows")]
    EnsureDropTargets(&'static str),
    Tray(win_tray::TrayCommand),
    BackgroundUploadFinished,
}

#[allow(dead_code)]
fn classify_paths(paths: Vec<PathBuf>) -> Vec<DroppedEntry> {
    paths
        .into_iter()
        .map(|p| {
            let is_dir = p.is_dir();
            DroppedEntry {
                path: p.to_string_lossy().to_string(),
                is_dir,
            }
        })
        .collect()
}

fn resolve_project_dirs() -> (PathBuf, PathBuf) {
    if let Ok(env_data) = env::var("DATA_DIR") {
        let data = PathBuf::from(env_data);
        let app_data = data.parent().unwrap_or(&data).join("app_data");
        return (data, app_data);
    }

    if let Ok(exe_path) = env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            // 1. Check <exe_dir>\data (when exe sits in D:\Yousef\file_retriever\)
            let candidate1 = exe_dir.join("data");
            if candidate1.exists() {
                return (candidate1, exe_dir.join("app_data"));
            }
            // 2. Check <exe_dir>\..\..\..\data (when running from desktop\target\release\)
            if let Some(proj_root) = exe_dir
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
            {
                let candidate2 = proj_root.join("data");
                if candidate2.exists() {
                    return (candidate2, proj_root.join("app_data"));
                }
            }
            // 3. End-user standalone install: store runtime data in %LOCALAPPDATA%\DriveVault
            if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
                let user_root = PathBuf::from(local_app_data).join("DriveVault");
                let data = user_root.join("data");
                let app_data = user_root.join("app_data");
                let _ = fs::create_dir_all(&data);
                let _ = fs::create_dir_all(&app_data);
                return (data, app_data);
            }
            // 4. Fallback: create <exe_dir>\data next to the executable
            let _ = fs::create_dir_all(&candidate1);
            return (candidate1, exe_dir.join("app_data"));
        }
    }

    let fallback_root = PathBuf::from(r"D:\Yousef\file_retriever");
    let data = fallback_root.join("data");
    let app_data = fallback_root.join("app_data");
    let _ = fs::create_dir_all(&data);
    (data, app_data)
}

fn main() {
    let (data_dir, app_data_dir) = resolve_project_dirs();
    let _ = fs::create_dir_all(&data_dir);
    let _ = fs::create_dir_all(&app_data_dir);

    logger::init(&app_data_dir);
    let upload_queue = UploadQueueManager::new(&app_data_dir);
    let protected_mtps = upload_queue.all_protected_source_paths();
    win_shell::cleanup_stale_temp_dirs(&protected_mtps);
    std::panic::set_hook(Box::new(|info| {
        logger::log("PANIC", &format!("{info}"));
    }));

    let project_root = data_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| data_dir.clone());
    let supabase = load_supabase_config(&project_root).map(SupabaseBackend::new);
    logger::log(
        "SYSTEM",
        &format!(
            "exe={:?} data_dir={:?} app_data_dir={:?} supabase={}",
            env::current_exe().ok(),
            data_dir,
            app_data_dir,
            supabase.is_some()
        ),
    );

    let progress = ProgressTracker::new();
    let state = Arc::new(AppState {
        data_dir,
        auth: AuthManager::new(&app_data_dir),
        history: HistoryManager::new(&app_data_dir),
        metadata: MetadataStore::new(&app_data_dir),
        supabase,
        progress: ProgressTracker::new(),
        tasks: TaskManager::with_persistence_dir(&app_data_dir),
        undo: UndoManager::new(&app_data_dir),
        upload_queue,
        access: AccessControlManager::new(&app_data_dir),
    });
    drop(progress);
    let state_for_loop = Arc::clone(&state);

    let port = start_local_server(state).expect("Failed to start local desktop server");
    let url = format!("http://127.0.0.1:{port}/");
    logger::log("SYSTEM", &format!("Local server listening on {url}"));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut window_builder = WindowBuilder::new()
        .with_title("Drive Vault — File Retriever")
        .with_inner_size(LogicalSize::new(1240.0, 800.0))
        .with_min_inner_size(LogicalSize::new(900.0, 620.0))
        .with_window_icon(load_app_icon());

    #[cfg(target_os = "windows")]
    {
        window_builder = window_builder.with_taskbar_icon(load_app_icon());
    }

    let window = window_builder
        .build(&event_loop)
        .expect("Failed to create desktop window");

    let webview_data_dir = app_data_dir.join("webview2");
    let _ = fs::create_dir_all(&webview_data_dir);
    let mut web_context = WebContext::new(Some(webview_data_dir));

    // Keep a no-op drag_drop_handler so wry calls SetAllowExternalDrop(false)
    // (blocking WebView2 from navigating to dropped files); our NativeDropManager
    // below replaces wry's one-shot IDropTarget across the parent & all child HWNDs.
    let webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(&url)
        .with_drag_drop_handler(|_| true)
        .build(&window)
        .expect("Failed to initialize WebView2");

    #[cfg(target_os = "windows")]
    let mut drop_manager = {
        let drop_proxy = proxy.clone();
        let mgr = win_drop::NativeDropManager::new(window.hwnd(), move |evt| match evt {
            win_drop::NativeDropEvent::Enter(items) => {
                let entries = items
                    .into_iter()
                    .map(|it| DroppedEntry {
                        path: it.path,
                        is_dir: it.is_dir,
                    })
                    .collect();
                let _ = drop_proxy.send_event(UserEvent::DragEnter(entries));
            }
            win_drop::NativeDropEvent::Leave => {
                let _ = drop_proxy.send_event(UserEvent::DragLeave);
            }
            win_drop::NativeDropEvent::Drop(items) => {
                let entries = items
                    .into_iter()
                    .map(|it| DroppedEntry {
                        path: it.path,
                        is_dir: it.is_dir,
                    })
                    .collect();
                let _ = drop_proxy.send_event(UserEvent::Drop(entries));
            }
        });

        let tick_proxy = proxy.clone();
        std::thread::spawn(move || {
            for delay_ms in [200u64, 400, 600, 1300, 2500] {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                if tick_proxy
                    .send_event(UserEvent::EnsureDropTargets("startup_tick"))
                    .is_err()
                {
                    return;
                }
            }
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3));
                if tick_proxy
                    .send_event(UserEvent::EnsureDropTargets("periodic"))
                    .is_err()
                {
                    return;
                }
            }
        });
        mgr
    };

    let tray_proxy = proxy.clone();
    let tray = win_tray::SystemTray::start(move |cmd| {
        let _ = tray_proxy.send_event(UserEvent::Tray(cmd));
    });

    #[cfg(target_os = "windows")]
    fn set_prevent_sleep(active: bool) {
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        // ES_SYSTEM_REQUIRED keeps CPU/network awake while allowing monitor/screen to turn off normally.
        let flags = if active {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            SetThreadExecutionState(flags);
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn set_prevent_sleep(_active: bool) {}

    let monitor_proxy = proxy.clone();
    let monitor_state = Arc::clone(&state_for_loop);
    std::thread::spawn(move || {
        let mut was_busy = false;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(400));
            let snap = monitor_state.progress.snapshot();
            let is_busy = monitor_state.tasks.has_active()
                || (snap.active
                    && matches!(
                        snap.operation.as_str(),
                        "upload" | "inspect" | "download" | "delete" | "migrate"
                    ));
            if is_busy && !was_busy {
                set_prevent_sleep(true);
                logger::log("POWER", "Preventing Windows Sleep during active task (screen can still turn off)");
            } else if was_busy && !is_busy {
                set_prevent_sleep(false);
                logger::log("POWER", "All tasks finished — normal Windows Sleep restored");
                let _ = monitor_proxy.send_event(UserEvent::BackgroundUploadFinished);
            }
            was_busy = is_busy;
        }
    });

    let mut hidden_for_upload = false;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let snap = state_for_loop.progress.snapshot();
                let is_busy = state_for_loop.tasks.has_active()
                    || (snap.active
                        && matches!(
                            snap.operation.as_str(),
                            "upload" | "inspect" | "download" | "delete" | "migrate"
                        ));
                if is_busy {
                    hidden_for_upload = true;
                    window.set_visible(false);
                    logger::log(
                        "TRAY",
                        &format!(
                            "Window closed during active '{}' ({}) — hiding to system tray",
                            snap.operation, snap.title
                        ),
                    );
                    if let Some(ref t) = tray {
                        t.show_balloon(
                            "Drive Vault — Running in Background",
                            "Your upload/transfer is still running. Click the tray icon to reopen.",
                        );
                    }
                } else {
                    logger::log("SYSTEM", "Window close requested");
                    if let Some(ref t) = tray {
                        t.remove();
                    }
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Tray(cmd)) => match cmd {
                win_tray::TrayCommand::ShowWindow => {
                    hidden_for_upload = false;
                    window.set_visible(true);
                    window.set_focus();
                }
                win_tray::TrayCommand::CancelAndExit => {
                    logger::log("TRAY", "User chose Cancel Upload & Exit from tray menu");
                    state_for_loop.progress.request_cancel();
                    state_for_loop.tasks.cancel_all();
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    if let Some(ref t) = tray {
                        t.remove();
                    }
                    *control_flow = ControlFlow::Exit;
                }
                win_tray::TrayCommand::Exit => {
                    logger::log("TRAY", "User chose Exit from tray menu");
                    if let Some(ref t) = tray {
                        t.remove();
                    }
                    *control_flow = ControlFlow::Exit;
                }
            },
            Event::UserEvent(UserEvent::BackgroundUploadFinished) => {
                let minimized = window.is_minimized();
                if hidden_for_upload || minimized {
                    let recent = state_for_loop.tasks.recent_snapshots();
                    let (n_title, n_body) = if let Some(last) = recent.first() {
                        let status_label = match last.status.as_str() {
                            "failed" => "Failed",
                            "cancelled" => "Cancelled",
                            _ => "Complete",
                        };
                        (
                            format!("Drive Vault — Task {status_label}"),
                            if last.message.is_empty() {
                                format!("{} ({})", last.title, status_label)
                            } else {
                                format!("{}: {}", last.title, last.message)
                            },
                        )
                    } else {
                        (
                            "Drive Vault — Task Complete".to_string(),
                            "Your background operation has finished. Click the tray icon to open."
                                .to_string(),
                        )
                    };
                    logger::log("TRAY", &format!("Background task finished: {n_title}"));
                    if let Some(ref t) = tray {
                        t.show_balloon(&n_title, &n_body);
                    }
                }
            }
            #[cfg(target_os = "windows")]
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                drop_manager.ensure_registered("focus");
            }
            #[cfg(target_os = "windows")]
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                drop_manager.ensure_registered("resize");
            }
            Event::UserEvent(user_event) => match user_event {
                #[cfg(target_os = "windows")]
                UserEvent::EnsureDropTargets(reason) => {
                    drop_manager.ensure_registered(reason);
                }
                UserEvent::DragEnter(items) => {
                    if let Ok(json) = serde_json::to_string(&items) {
                        let script = format!(
                            "window.__onNativeDragEnter && window.__onNativeDragEnter({json});"
                        );
                        if let Err(e) = webview.evaluate_script(&script) {
                            logger::log("DRAGDROP", &format!("evaluate_script DragEnter err: {e}"));
                        }
                    }
                }
                UserEvent::DragLeave => {
                    if let Err(e) = webview.evaluate_script(
                        "window.__onNativeDragLeave && window.__onNativeDragLeave();",
                    ) {
                        logger::log("DRAGDROP", &format!("evaluate_script DragLeave err: {e}"));
                    }
                }
                UserEvent::Drop(items) => {
                    if let Ok(json) = serde_json::to_string(&items) {
                        let script =
                            format!("window.__onNativeDrop && window.__onNativeDrop({json});");
                        if let Err(e) = webview.evaluate_script(&script) {
                            logger::log("DRAGDROP", &format!("evaluate_script Drop err: {e}"));
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    });
}
