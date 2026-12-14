# Drive Vault (File Retriever)

A Google Drive-style Windows desktop application built with **Rust** (`tao` + `wry` WebView2 + `rfd` native dialogs) backed by **Supabase** (Auth, Postgres metadata & fallback Storage) and a **multi-account Google Drive storage pool** (via Supabase Edge Function `gdrive-proxy`), with full **Arabic & English** support and automatic Local Mode fallback.

---

## Download & Run (End Users — Windows x64)

No Rust, Python, or setup required:

1. Download the latest release ZIP from **[GitHub Releases](https://github.com/Yousef-Ashraff/Drive-Vault/releases/latest)** (`DriveVault-v1.3.0-Windows-x64.zip`).
2. Right-click the ZIP → **Extract All...**
3. Double-click **`DriveVault.exe`**.
4. Create an account (confirm your email) and sign in.

---

## Key Features

### Storage & Multi-Drive Upload Pipeline
- **Multi-Google Drive + Supabase Storage Pool**: Connect multiple 15 GB Google Drive accounts together with Supabase Storage as automatic fallback.
- **Smart Failover Upload Pipeline**:
  - Prefetches free space in memory with a 5 MB safety buffer.
  - **Folder Affinity**: Keeps files in the same folder on the same Google Drive whenever space allows, spilling over cleanly to the next Google Drive and finally Supabase Storage.
  - **Smart Retries**: Up to 5 exponential-backoff retries per storage on transient network/5xx errors; immediate failover on quota errors.
  - **Empty-Folder Migration**: If an empty folder's storage is full when uploading a file, the folder automatically moves to a storage with space and cleans up the empty copy.
- **Google Drive Sync**: Folders and files created directly on `drive.google.com` inside any connected root folder sync automatically into Drive Vault on sign-in, `Ctrl+R`/`F5`, or clicking **↻ Refresh**, with exact storage account metadata.
- **Combined Storage Capacity Bar & Breakdown**: Footer progress bar showing total combined capacity across all Google Drives + Supabase, plus a drop-up **Storage Capacity Details** menu with per-storage usage, free space, and file counts.

### Admin Panel & Members Directory
- **Admin In-App Storage Manager**: Admins can connect new 15 GB Google Drive accounts (with live OAuth + folder verification and a built-in step-by-step guide with clickable links & 1-click Copy buttons) or remove empty dynamically added Drives — credentials stay server-side in an RLS-locked `public.storage_accounts` table.
- **Member Management**:
  - **Admins** see the **Admin** panel with KPI cards, live search, active/pending status, **Make Admin / Remove Admin** role controls, and permanent **Remove** member actions.
  - **Regular Members** see a read-only **Members** directory.

### Authentication & Security
- **Sign Up & Sign In** (username or email) via Supabase Auth with strict username/email validation, live password strength indicator, and server-side duplicate checks (`check_signup_availability` RPC).
- **Email Confirmation & Resend**: Sends confirmation emails on sign up with a clean confirmation landing page (`docs/confirm-email.html`) and a 1-click **Resend Confirmation Email** button.
- **Forgot Password**: Guided 2-step password reset flow accepting reset codes, browser redirect URLs, or 6-digit OTP codes (`docs/reset-password.html`).
- **Row-Level Security (RLS)**: Server-side admin enforcement in `gdrive-proxy`; users cannot self-promote `is_admin`, and Google OAuth credentials never leave Supabase Edge Functions.

### Desktop Experience
- **Google-Like Search Bar**: Per-user recent searches + live Arabic/Latin normalized & fuzzy suggestions as you type.
- **Rich Metadata & Audit Trail**: Tracks who created, uploaded, modified, and downloaded each folder/file, exact **Stored In** and **Full Path** (including mixed-storage folders), download counts, SHA-256 checksums, and activity timeline.
- **Smart Upload Conflict Checks**: Detects exact duplicate folders/files and shows a file-by-file diff modal (**Replace Existing Folder** vs **Add New Files to Existing Folder**).
- **Drag-and-Drop, Clipboard Paste & Undo/Redo**: Native Windows drag-and-drop, `Ctrl+V` paste from File Explorer, live per-file progress bar, native downloads (file, `.zip`, or folder copy), and `Ctrl+Z` / `Ctrl+Y` undo & redo.
- **Custom App Icon**: Custom **DV** icon embedded in the window title bar, Windows taskbar, Alt+Tab, and File Explorer.
- **Keyboard Shortcuts**: `Ctrl+R`/`F5` (soft refresh & Google Drive sync while staying signed in), `Ctrl+V`, `Ctrl+C`, `Ctrl+Z`, `Ctrl+Y`, `Ctrl+K`, `Ctrl+U`, `Ctrl+D`, `Delete`, Arrow keys, `Backspace`, `Esc`, and `Ctrl+/` for the shortcuts guide.

---

## Project Structure

```text
├── desktop/                          # Rust desktop application (tao + wry + tiny_http + reqwest)
│   ├── assets/                       # Multi-res app_icon.ico, app_icon_64.rgba & app.rc
│   ├── src/
│   │   ├── main.rs                   # Native Windows window, icon, WebView2 & drag-and-drop
│   │   ├── server.rs                 # Local HTTP API & Local/Supabase router
│   │   ├── supabase.rs               # Supabase Auth, Postgres REST, multi-Drive pool & sync
│   │   ├── storage.rs                # Local storage, hashing, conflict diff & ZIP engine
│   │   ├── search.rs                 # Arabic/Latin normalization & fuzzy suggestion engine
│   │   ├── auth.rs                   # Local authentication fallback
│   │   ├── metadata.rs               # Local audit-trail & activity store
│   │   ├── progress.rs               # Live per-file progress tracker
│   │   ├── clipboard.rs              # Native Windows CF_HDROP clipboard reader (Ctrl+V)
│   │   └── undo.rs                   # Undo/Redo backup manager (Ctrl+Z / Ctrl+Y)
│   ├── ui/index.html                 # Google Drive-style frontend UI & Admin Panel
│   ├── build.rs                      # Embeds Windows .ico resource into the .exe
│   └── Cargo.toml
├── supabase/
│   ├── setup.sql                     # Full SQL schema, triggers, RLS, RPCs & storage bucket
│   ├── functions/gdrive-proxy/       # Edge Function: multi-Drive proxy, sync & admin APIs
│   └── migrate_local_data.py         # Optional local-to-cloud migration helper
├── docs/                             # GitHub Pages site (homepage, privacy, reset & confirm)
├── build_release_zip.ps1             # Tests, compiles release .exe (embedded config) & zips
├── run_app.bat                       # One-click developer launcher
└── .env.example                      # Environment variable template
```

---

## Quick Start (Developers — One-Click Launcher)

After cloning the repo, double-click **`run_app.bat`** (or run from Command Prompt):

```bat
run_app.bat           REM Build automatically (first run) & launch Drive Vault
run_app.bat rebuild   REM Rebuild release .exe after editing code & launch
run_app.bat build     REM Build release .exe without launching
run_app.bat dev       REM Run directly in fast debug mode (cargo run)
run_app.bat test      REM Run all Rust unit tests
```

> On first run, `run_app.bat` automatically creates `.env` from `.env.example` (starting in **Local Mode**). To connect to **Supabase Cloud**, fill in `SUPABASE_URL`, `SUPABASE_ANON_KEY`, `SUPABASE_BUCKET`, and `STORAGE_PROVIDER=gdrive` in `.env`.

---

## Developer Setup & Packaging (Windows)

### 1. Prerequisites
- **Rust** (`rustup` — `x86_64-pc-windows-gnu` with WinLibs MinGW-w64, or MSVC with C++ Build Tools)
- **WebView2 Runtime** (pre-installed on Windows 10/11)

### 2. Supabase & Google Drive Setup (Cloud Mode)
1. Run [supabase/setup.sql](supabase/setup.sql) in your Supabase **SQL Editor**.
2. Deploy `supabase/functions/gdrive-proxy/index.ts` as the `gdrive-proxy` Edge Function (`verify_jwt = true`) and set secrets `GDRIVE_CLIENT_ID`, `GDRIVE_CLIENT_SECRET`, `GDRIVE_REFRESH_TOKEN`, `GDRIVE_ROOT_FOLDER_ID`.
3. Promote your initial admin user in SQL:
   ```sql
   UPDATE public.profiles SET is_admin = true WHERE email = 'your-email@example.com';
   ```
4. In Supabase **Authentication → URL Configuration**, set **Site URL** to your GitHub Pages URL and add `.../confirm-email.html` and `.../reset-password.html` to **Redirect URLs**.
5. *(Recommended)* Configure custom SMTP in **Authentication → SMTP Settings** to avoid the Free-tier 2 emails/hour limit.

### 3. Test, Build & Package a Standalone Release ZIP

```powershell
powershell -ExecutionPolicy Bypass -File .\build_release_zip.ps1 -Version v1.3.0
```

This runs `cargo test`, embeds the Supabase Cloud config from `.env` into the release `.exe`, bundles `WebView2Loader.dll` (x64), and outputs `dist/DriveVault-v1.3.0-Windows-x64.zip`.
