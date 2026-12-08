# Drive Vault (File Retriever)

A Google Drive-style Windows desktop application built with **Rust** (`tao` + `wry` WebView2 + `rfd` native dialogs) with full **Arabic & English** support, **Supabase Cloud** backend (plus automatic Local Mode fallback), live Google-like search, drag-and-drop & clipboard uploads, conflict diff resolution, audit-trail metadata, and keyboard shortcuts.

## Features

- **Authentication**: Sign Up & Sign In (username or email) via Supabase Auth (or local hashed credentials in Local Mode).
- **Google-Like Search Bar**: Recent searches dropdown per user + live Arabic/Latin normalized & fuzzy suggestions as you type.
- **Metadata & Audit Trail**: Tracks who created, uploaded, modified, and downloaded each folder/file, timestamps, download counts, SHA-256 checksums, and an activity timeline.
- **Google Drive-Style Navigation**:
  - **My Drive (Root)**: Folder grid with Create Folder & Upload Folder (button, drag-and-drop, or `Ctrl+V`).
  - **Inside a Folder**: File table with Upload File(s) (button, drag-and-drop, or `Ctrl+V`).
- **Smart Upload Conflict Checks**:
  - Exact duplicate folder + exact files → warns without duplicating.
  - Same folder name with different files → shows a file-by-file diff modal (**Replace Existing Folder** vs **Add New Files to Existing Folder**).
  - Duplicate file inside a folder → warns and skips without overwriting.
- **Native Downloads, Delete & Undo/Redo**: Save files directly or folders as `.zip` / folder copy; delete with confirmation; **`Ctrl+Z` / `Ctrl+Y`** undo & redo (including restoring deleted files/folders).
- **Live Progress Bar**: Per-file progress indicator during uploads, deletes, and downloads.
- **Keyboard Shortcuts**: `Ctrl+R`/`F5` (soft refresh while staying signed in), `Ctrl+V` (paste from File Explorer), `Ctrl+C`, `Ctrl+Z`, `Ctrl+Y`, `Ctrl+K`, `Ctrl+U`, `Ctrl+D`, `Delete`, Arrow keys, `Backspace`, `Esc`, and `Ctrl+/` for the full shortcuts guide.

## Project Structure

```text
├── desktop/               # Rust desktop application (tao + wry + tiny_http + reqwest)
│   ├── src/
│   │   ├── main.rs        # Native Windows window, WebView2 & drag-and-drop bridge
│   │   ├── server.rs      # Local HTTP API & Local/Supabase router
│   │   ├── supabase.rs    # Supabase Auth, Postgres REST & Storage client
│   │   ├── storage.rs     # Local storage, hashing, conflict diff & ZIP engine
│   │   ├── search.rs      # Arabic/Latin normalization & fuzzy suggestion engine
│   │   ├── auth.rs        # Local authentication fallback
│   │   ├── metadata.rs    # Local audit-trail & activity store
│   │   ├── progress.rs    # Live per-file progress tracker
│   │   ├── clipboard.rs   # Native Windows CF_HDROP clipboard reader (Ctrl+V)
│   │   └── undo.rs        # Undo/Redo backup manager (Ctrl+Z / Ctrl+Y)
│   ├── ui/index.html      # Google Drive-style frontend UI
│   └── Cargo.toml
├── supabase/
│   ├── setup.sql          # One-click SQL schema, triggers, RLS & storage bucket
│   └── migrate_local_data.py
├── app/                   # Standalone Python core retriever module
├── tests/                 # Python unit tests
├── main.py                # Python CLI test runner
├── requirements.txt       # Python dependencies
└── .env.example           # Environment variable template
```

## Quick Start (One-Click Launcher)

After cloning the repo, double-click **`run_app.bat`** (or run from Command Prompt):

```bat
run_app.bat           REM Build automatically (first run) & launch Drive Vault
run_app.bat rebuild   REM Rebuild release .exe after editing code & launch
run_app.bat build     REM Build release .exe without launching
run_app.bat dev       REM Run directly in fast debug mode (cargo run)
run_app.bat test      REM Run all Rust (and Python) unit tests
```

> On first run, `run_app.bat` automatically creates `.env` from `.env.example` (starting in **Local Mode**). To use **Supabase Cloud**, paste your `SUPABASE_URL` and `SUPABASE_ANON_KEY` into `.env`.

## Developer Setup (Windows)

### 1. Prerequisites
- **Rust** (`rustup` — MSVC with C++ Build Tools, or `x86_64-pc-windows-gnu` with WinLibs MinGW-w64)
- **WebView2 Runtime** (pre-installed on Windows 10/11)
- *(Optional)* Python 3.11+ for running `supabase/migrate_local_data.py` or the Python core CLI

### 2. Configure `.env`
Copy `.env.example` to `.env`:

```powershell
Copy-Item .env.example .env
```

- **Local Mode**: Leave `SUPABASE_URL` and `SUPABASE_ANON_KEY` blank.
- **Supabase Cloud Mode**:
  1. Run [supabase/setup.sql](supabase/setup.sql) once in your Supabase **SQL Editor**.
  2. Paste your `SUPABASE_URL` and `SUPABASE_ANON_KEY` (from **Project Settings → API**) into `.env`.

### 3. Test & Build the Desktop `.exe`

```powershell
cd desktop
cargo test
cargo build --release
```

Copy the executable and `WebView2Loader.dll` (x64) to the project root to run standalone:

```powershell
Copy-Item .\target\release\file_retriever_desktop.exe ..\file_retriever.exe -Force
```

*(Ensure `WebView2Loader.dll` from `desktop\target\release\build\webview2-com-sys*\out\x64\` is placed beside `file_retriever.exe`.)*
