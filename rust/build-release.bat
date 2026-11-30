@echo off
setlocal enabledelayedexpansion
cd /d "%~dp0"

rem ============================================================
rem  One-click package for the Rust build (ASCII only on purpose:
rem  cmd.exe parses .bat files with the OEM code page, so UTF-8
rem  Chinese text inside a .bat breaks line parsing on some systems).
rem
rem  Output:
rem    dist\FileToolbox-Rust\FileToolbox-Rust.exe
rem    dist\FileToolbox-Rust\bin\mozjpeg\...
rem    dist\FileToolbox-Rust.zip
rem
rem  Default toolchain: MSVC (no redist needed, CRT is static).
rem  Pass --gnu or set RC_TC=stable-x86_64-pc-windows-gnu to build
rem  the MinGW variant instead.
rem ============================================================

set "TC=stable-x86_64-pc-windows-msvc"
set "TRIPLE=x86_64-pc-windows-msvc"
set "USE_GNU="
if /i "%~1"=="--gnu" set "USE_GNU=1"
echo %RC_TC% | findstr /i "gnu" >nul && set "USE_GNU=1"
if defined RC_TC (
    set "TC=%RC_TC%"
    set "TRIPLE=x86_64-pc-windows-msvc"
    echo %RC_TC% | findstr /i "gnu" >nul && set "TRIPLE=x86_64-pc-windows-gnu"
)
if defined USE_GNU (
    set "TC=stable-x86_64-pc-windows-gnu"
    set "TRIPLE=x86_64-pc-windows-gnu"
)

echo [1/5] Checking toolchain ...
cargo +%TC% --version >nul 2>nul
if errorlevel 1 (
    echo [ERROR] Rust toolchain not found: %TC%
    echo         Run: rustup toolchain install %TC% --profile minimal
    pause
    exit /b 1
)
echo        %TC% ^(target %TRIPLE%^)

if defined USE_GNU (
    set "MINGW="
    for %%D in (
        "D:\code\sdk\mingw64root\mingw64\bin"
        "C:\msys64\mingw64\bin"
        "C:\mingw64\bin"
        "%ProgramFiles%\mingw64\bin"
        "%ProgramFiles%\WinLibs\mingw64\bin"
    ) do (
        if exist "%%~D\x86_64-w64-mingw32-gcc.exe" if not defined MINGW set "MINGW=%%~D"
    )
    if defined MINGW (
        set "PATH=!MINGW!;!PATH!"
        echo        MinGW: !MINGW!
    ) else (
        where x86_64-w64-mingw32-gcc.exe >nul 2>nul
        if errorlevel 1 (
            echo [ERROR] MinGW-w64 not found: x86_64-w64-mingw32-gcc.exe
            echo         Unzip MinGW to D:\code\sdk\mingw64root or C:\msys64\mingw64,
            echo         or add its bin folder to PATH, then retry.
            pause
            exit /b 1
        )
        echo        Using MinGW from PATH
    )
)

echo [2/5] Building release ...
cargo +%TC% build --release --target %TRIPLE% -p ft-app
if errorlevel 1 goto fail

set "OUT=dist\FileToolbox-Rust"
echo [3/5] Assembling %OUT% ...
if exist "%OUT%" rd /s /q "%OUT%"
mkdir "%OUT%" 2>nul
copy /y "target\%TRIPLE%\release\ft-app.exe" "%OUT%\FileToolbox-Rust.exe" >nul
if errorlevel 1 goto fail

if exist "..\bin\mozjpeg" (
    xcopy /e /i /y "..\bin\mozjpeg" "%OUT%\bin\mozjpeg" >nul
    echo        Bundled bin\mozjpeg
) else (
    echo [WARN] ..\bin\mozjpeg not found: image compression uses the built-in encoder
)

if exist "..\bin\ffmpeg\ffmpeg.exe" (
    xcopy /e /i /y "..\bin\ffmpeg" "%OUT%\bin\ffmpeg" >nul
    echo        Bundled bin\ffmpeg
)

echo [4/5] Creating zip ...
if exist "dist\FileToolbox-Rust.zip" del /q "dist\FileToolbox-Rust.zip"
powershell -NoProfile -Command "Compress-Archive -Path '%OUT%\*' -DestinationPath 'dist\FileToolbox-Rust.zip' -Force" >nul
if errorlevel 1 (
    echo [WARN] zip failed, the exe is still usable
) else (
    echo        dist\FileToolbox-Rust.zip
)

echo [5/5] Smoke test ...
start "" "%OUT%\FileToolbox-Rust.exe"
powershell -NoProfile -Command "Start-Sleep -Seconds 3; $p=Get-Process -Name 'FileToolbox-Rust' -ErrorAction SilentlyContinue; if ($p) { '        OK PID=' + $p[0].Id; Stop-Process -Id $p[0].Id -Force } else { '        [WARN] process did not start; run the exe manually' }"

echo.
echo Done: %OUT%\FileToolbox-Rust.exe
dir /b "%OUT%"
exit /b 0

:fail
echo.
echo [FAILED] Build or packaging failed. See the output above.
pause
exit /b 1
