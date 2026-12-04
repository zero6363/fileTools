@echo off
rem ============================================================
rem  One-click package for the debug build.
rem
rem  Output (update folder):
rem    dist\FileToolbox-Rust-debug\FileToolbox-Rust.exe
rem    dist\FileToolbox-Rust-debug\bin\mozjpeg\...
rem    dist\FileToolbox-Rust-debug\bin\ffmpeg\...
rem
rem  Kept ASCII-only on purpose: cmd.exe parses .bat files with the
rem  OEM code page, so UTF-8 Chinese text can break line parsing.
rem ============================================================
setlocal
cd /d "%~dp0"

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

echo [1/3] Building debug binary ...
cargo build -p ft-app
if errorlevel 1 goto fail

set "OUT=dist\FileToolbox-Rust-debug"
echo [2/3] Updating %OUT% ...
if not exist "%OUT%" mkdir "%OUT%"
copy /y "target\debug\ft-app.exe" "%OUT%\FileToolbox-Rust.exe" >nul
if errorlevel 1 goto fail

if exist "..\bin\mozjpeg" (
    xcopy /e /i /y "..\bin\mozjpeg" "%OUT%\bin\mozjpeg" >nul
    echo        Bundled bin\mozjpeg
)
if exist "..\bin\ffmpeg\ffmpeg.exe" (
    xcopy /e /i /y "..\bin\ffmpeg" "%OUT%\bin\ffmpeg" >nul
    echo        Bundled bin\ffmpeg
)

echo [3/3] Done.
echo        %OUT%\FileToolbox-Rust.exe
exit /b 0

:fail
echo.
echo [FAILED] Build or packaging failed. See the messages above.
pause
exit /b 1
