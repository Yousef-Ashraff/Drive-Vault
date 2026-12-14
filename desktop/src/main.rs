#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod auth;
mod clipboard;
mod metadata;
mod progress;
mod search;
mod server;
mod storage;
mod supabase;
mod undo;

use serde::Serialize;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
#[cfg(target_os = "windows")]
use tao::platform::windows::WindowBuilderExtWindows;
use tao::window::{Icon, WindowBuilder};
use wry::{DragDropEvent, WebContext, WebViewBuilder};

const APP_ICON_RGBA_64: &[u8] = include_bytes!("../assets/app_icon_64.rgba");

fn load_app_icon() -> Option<Icon> {
    Icon::from_rgba(APP_ICON_RGBA_64.to_vec(), 64, 64).ok()
}

use crate::auth::AuthManager;
use crate::metadata::MetadataStore;
use crate::progress::ProgressTracker;
use crate::search::HistoryManager;
use crate::server::{start_local_server, AppState};
use crate::supabase::{load_supabase_config, SupabaseBackend};
use crate::undo::UndoManager;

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
}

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

    let project_root = data_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| data_dir.clone());
    let supabase = load_supabase_config(&project_root).map(SupabaseBackend::new);

    let state = Arc::new(AppState {
        data_dir,
        auth: AuthManager::new(&app_data_dir),
        history: HistoryManager::new(&app_data_dir),
        metadata: MetadataStore::new(&app_data_dir),
        supabase,
        progress: ProgressTracker::new(),
        undo: UndoManager::new(&app_data_dir),
    });

    let port = start_local_server(state).expect("Failed to start local desktop server");
    let url = format!("http://127.0.0.1:{port}/");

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

    let webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(&url)
        .with_drag_drop_handler(move |event| {
            match event {
                DragDropEvent::Enter { paths, .. } => {
                    let _ = proxy.send_event(UserEvent::DragEnter(classify_paths(paths)));
                }
                DragDropEvent::Leave => {
                    let _ = proxy.send_event(UserEvent::DragLeave);
                }
                DragDropEvent::Drop { paths, .. } => {
                    let _ = proxy.send_event(UserEvent::Drop(classify_paths(paths)));
                }
                _ => {}
            }
            // Return true to prevent WebView2 from opening dropped files in the page
            true
        })
        .build(&window)
        .expect("Failed to initialize WebView2");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(user_event) => match user_event {
                UserEvent::DragEnter(items) => {
                    if let Ok(json) = serde_json::to_string(&items) {
                        let script = format!(
                            "window.__onNativeDragEnter && window.__onNativeDragEnter({json});"
                        );
                        let _ = webview.evaluate_script(&script);
                    }
                }
                UserEvent::DragLeave => {
                    let _ = webview.evaluate_script(
                        "window.__onNativeDragLeave && window.__onNativeDragLeave();",
                    );
                }
                UserEvent::Drop(items) => {
                    if let Ok(json) = serde_json::to_string(&items) {
                        let script =
                            format!("window.__onNativeDrop && window.__onNativeDrop({json});");
                        let _ = webview.evaluate_script(&script);
                    }
                }
            },
            _ => {}
        }
    });
}
