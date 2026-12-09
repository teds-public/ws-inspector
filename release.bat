@echo off
:: Build self-contained release binaries into dist\ (C runtime linked in, so no installs are
:: needed on the target PC besides Chrome or Edge). Copy the dist folder anywhere.
setlocal
cd /d "%~dp0"
set "code=0"

where cargo >nul 2>&1
if errorlevel 1 (
    echo cargo not found. Install Rust from https://rustup.rs and open a new terminal.
    set "code=1"
    goto :pause
)
echo Building portable release binaries...
set "RUSTFLAGS=-C target-feature=+crt-static"
cargo build --release -p wsi-gui --target-dir "target\dist"
if errorlevel 1 (
    set "code=%errorlevel%"
    echo Build failed with code %errorlevel%.
    goto :pause
)
if exist "dist" rmdir /s /q "dist"
mkdir "dist"
if errorlevel 1 (
    set "code=1"
    echo Cannot create dist. Is a program from it still running?
    goto :pause
)
copy /y "target\dist\release\ws-inspector.exe" "dist\" >nul
echo Ready: "%~dp0dist"
echo Copy ws-inspector.exe to any Windows PC with Chrome or Edge and open it.

:pause
:: A double-clicked window closes on exit and takes the output with it, so wait
:: there. An interactive cmd.exe keeps the output on screen and a Git Bash call
:: sets MSYSTEM, so neither needs the prompt.
echo "%cmdcmdline%" | findstr /i /c:"/c" >nul
if errorlevel 1 exit /b %code%
if defined MSYSTEM exit /b %code%
pause
exit /b %code%
