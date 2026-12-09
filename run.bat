@echo off
:: Build if needed, then open the ws-inspector desktop window.
:: "run.bat demo" also starts the echo server and opens its test page.
:: "run.bat tui" uses the terminal UI instead. Other arguments go to the tool,
:: e.g. run.bat --url https://example.com --open
setlocal
cd /d "%~dp0"
set "code=0"
set "mode=gui"
if /i "%~1"=="help" goto :usage
if /i "%~1"=="demo" set "mode=demo"
if /i "%~1"=="tui" set "mode=tui"

:: Everything after "demo" or "tui" is passed on; otherwise all arguments are.
set "args="
if "%mode%"=="gui" goto :check
:collect
shift
if "%~1"=="" goto :check
set args=%args% %1
goto :collect

:check
where cargo >nul 2>&1
if errorlevel 1 (
    echo cargo not found. Install Rust from https://rustup.rs and open a new terminal.
    set "code=1"
    goto :pause
)
cargo build --release --bins
if errorlevel 1 (
    set "code=%errorlevel%"
    echo Build failed with code %errorlevel%.
    goto :pause
)
goto :%mode%

:gui
echo Opening the WS Inspector window. Close it to stop the browser and the proxy.
"target\release\ws-inspector-gui.exe" %*
set "code=%errorlevel%"
goto :pause

:tui
"target\release\ws-inspector.exe" --open %args%
set "code=%errorlevel%"
goto :pause

:demo
:: The title lets the script close exactly this server window afterwards.
start "wsi-echo-server" /min "target\release\echo-server.exe" --port 8080 --tls-port 8443
echo Opening the WS Inspector window with the test page. Close it to stop everything.
"target\release\ws-inspector-gui.exe" --open --url "http://localhost:8080/" %args%
set "code=%errorlevel%"
taskkill /fi "WINDOWTITLE eq wsi-echo-server*" /t /f >nul 2>&1
goto :pause

:usage
echo Usage: %~nx0 [demo ^| tui] [options]
echo   (no argument)  open the desktop window
echo   demo           also start the echo server and open http://localhost:8080/
echo   tui            use the terminal UI instead of the window
echo Options:
echo   --open         open the browser right away
echo   --url URL      open URL in the first tab
echo   --browser PATH use this chrome.exe or msedge.exe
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
