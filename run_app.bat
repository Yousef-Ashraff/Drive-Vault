@echo off
setlocal enabledelayedexpansion

REM ============================================================================
REM Drive Vault - One-Click Launcher & Dev Helper
REM Usage:
REM   run_app.bat           -> Launch app (auto-builds exe on first run)
REM   run_app.bat rebuild   -> Rebuild release .exe after code edits & launch
REM   run_app.bat build     -> Build release .exe without launching
REM   run_app.bat dev       -> Run directly with cargo run (fast dev mode)
REM   run_app.bat test      -> Run Rust (and optional Python) unit tests
REM ============================================================================

cd /d "%~dp0"
set "ROOT=%~dp0"
set "CMD=%~1"
if "%CMD%"=="" set "CMD=run"

REM Add Cargo and WinLibs MinGW (if installed via winget) to PATH automatically
if exist "%USERPROFILE%\.cargo\bin" set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
for /d %%D in ("%LOCALAPPDATA%\Microsoft\WinGet\Packages\BrechtSanders.WinLibs*") do (
    if exist "%%D\mingw64\bin" set "PATH=%%D\mingw64\bin;!PATH!"
)

REM Auto-create .env from .env.example on first run so Local Mode works out of the box
if not exist "%ROOT%.env" (
    if exist "%ROOT%.env.example" (
        copy /y "%ROOT%.env.example" "%ROOT%.env" >nul
        echo [INFO] Created .env from .env.example ^(Local Mode enabled by default^).
        echo [INFO] To use Supabase Cloud, paste SUPABASE_URL and SUPABASE_ANON_KEY in .env.
        echo.
    )
)

if /i "%CMD%"=="test" goto :do_test
if /i "%CMD%"=="dev" goto :do_dev
if /i "%CMD%"=="rebuild" goto :do_build_and_launch
if /i "%CMD%"=="build" goto :do_build_only
if /i "%CMD%"=="run" goto :do_run

echo Unknown option: %CMD%
echo Usage: run_app.bat [run ^| rebuild ^| build ^| dev ^| test]
exit /b 1

:check_cargo
where cargo >nul 2>&1
if errorlevel 1 (
    echo [ERROR] Rust ^(cargo^) was not found on your system.
    echo         Install Rust from: https://rustup.rs
    echo         Or download a prebuilt file_retriever.exe from GitHub Releases.
    pause
    exit /b 1
)
exit /b 0

:do_test
call :check_cargo || exit /b 1
echo === Running Rust unit tests ===
cargo test --manifest-path "%ROOT%desktop\Cargo.toml"
if errorlevel 1 exit /b 1
if exist "%ROOT%venv\Scripts\pytest.exe" (
    echo.
    echo === Running Python unit tests ===
    "%ROOT%venv\Scripts\pytest.exe" -v "%ROOT%tests"
    if errorlevel 1 exit /b 1
)
echo.
echo [OK] All tests passed!
exit /b 0

:do_dev
call :check_cargo || exit /b 1
echo === Launching Drive Vault in dev mode ^(cargo run^) ===
cargo run --manifest-path "%ROOT%desktop\Cargo.toml"
exit /b %errorlevel%

:do_run
if exist "%ROOT%file_retriever.exe" (
    if exist "%ROOT%WebView2Loader.dll" (
        echo === Launching Drive Vault ===
        start "" "%ROOT%file_retriever.exe"
        exit /b 0
    )
)
echo [INFO] file_retriever.exe not built yet. Building release executable...
goto :do_build_and_launch

:do_build_only
call :build_release || exit /b 1
echo [OK] Build complete: "%ROOT%file_retriever.exe"
exit /b 0

:do_build_and_launch
call :build_release || exit /b 1
echo === Launching Drive Vault ===
start "" "%ROOT%file_retriever.exe"
exit /b 0

:build_release
call :check_cargo || exit /b 1
echo === Building Drive Vault ^(release^) ===
cargo build --release --manifest-path "%ROOT%desktop\Cargo.toml"
if errorlevel 1 (
    echo [ERROR] Cargo build failed.
    pause
    exit /b 1
)

copy /y "%ROOT%desktop\target\release\file_retriever_desktop.exe" "%ROOT%file_retriever.exe" >nul
if errorlevel 1 (
    echo [ERROR] Could not overwrite file_retriever.exe ^(close the running app first^).
    pause
    exit /b 1
)

REM Copy x64 WebView2Loader.dll alongside file_retriever.exe
set "WV_DLL="
for /f "delims=" %%F in ('dir /b /s "%ROOT%desktop\target\release\build\WebView2Loader.dll" 2^>nul ^| findstr /i "\\x64\\"') do (
    set "WV_DLL=%%F"
)
if defined WV_DLL (
    copy /y "!WV_DLL!" "%ROOT%WebView2Loader.dll" >nul
) else if not exist "%ROOT%WebView2Loader.dll" (
    echo [WARN] Could not locate x64 WebView2Loader.dll automatically.
)
exit /b 0