@echo off
rem ============================================================
rem  Test launcher for the Rust build (debug, no packaging).
rem
rem  Usage:
rem    (no args)                 start the GUI
rem    --page=8                  open page 8 (0-based)
rem    --cli 1 --src D:\samples  run the headless CLI instead
rem
rem  Kept ASCII-only on purpose: cmd.exe parses .bat files with the
rem  OEM code page, so UTF-8 Chinese text can break line parsing.
rem ============================================================
setlocal
cd /d "%~dp0"

rem A running instance locks target\debug\ft-app.exe, which makes the
rem build fail with "Access is denied". Ask the user to close it first
rem instead of killing a possibly running encode/merge task.
tasklist /FI "IMAGENAME eq ft-app.exe" 2>nul | find /I "ft-app.exe" >nul
if not errorlevel 1 (
    echo [WARN] ft-app.exe is still running.
    echo        Close it first - Windows locks the exe and the build cannot replace it.
    pause
    exit /b 1
)

where cargo >nul 2>nul
if errorlevel 1 (
    echo [ERROR] cargo not found. Install the Rust toolchain or add it to PATH.
    pause
    exit /b 1
)

echo [1/2] Building debug binary ...
cargo build -p ft-app
if errorlevel 1 (
    echo.
    echo [ERROR] Build failed - see the messages above.
    pause
    exit /b 1
)

set "APP=%~dp0target\debug\ft-app.exe"
if not exist "%APP%" (
    echo [ERROR] Binary not found: %APP%
    pause
    exit /b 1
)

echo [2/2] Starting %APP% %*
start "" "%APP%" %*
if errorlevel 1 (
    echo [ERROR] Failed to start the app.
    pause
    exit /b 1
)

endlocal
