@echo off
:: Build ws-inspector and echo-server in release mode; "build.bat test" also runs the test suite.
setlocal
cd /d "%~dp0"
set "code=0"

if "%~1"=="" goto :build
if /i "%~1"=="test" goto :build
if /i "%~1"=="help" goto :usage
echo Unknown command "%~1".
set "code=1"
goto :pause

:build
where cargo >nul 2>&1
if errorlevel 1 (
    echo cargo not found. Install Rust from https://rustup.rs and open a new terminal.
    set "code=1"
    goto :pause
)
echo Building release binaries...
cargo build --release --bins
if errorlevel 1 (
    set "code=%errorlevel%"
    echo Build failed with code %errorlevel%.
    goto :pause
)
echo Built:
echo   "%~dp0target\release\ws-inspector-gui.exe"   (desktop window)
echo   "%~dp0target\release\ws-inspector.exe"       (terminal UI)
echo   "%~dp0target\release\echo-server.exe"
if /i not "%~1"=="test" goto :pause

echo Running tests (needs Chrome or Edge, about 2 minutes)...
cargo test --workspace -- --test-threads=1
if errorlevel 1 (
    set "code=%errorlevel%"
    echo Tests failed with code %errorlevel%.
)
goto :pause

:usage
echo Usage: %~nx0 [test]
echo   (no argument)  build release binaries
echo   test           build, then run all tests
goto :pause

:pause
:: A double-clicked window closes on exit and takes the output with it, so wait
:: there. An interactive cmd.exe keeps the output on screen and a Git Bash call
:: sets MSYSTEM, so neither needs the prompt.
echo "%cmdcmdline%" | findstr /i /c:"/c" >nul
if errorlevel 1 exit /b %code%
if defined MSYSTEM exit /b %code%
pause
exit /b %code%
