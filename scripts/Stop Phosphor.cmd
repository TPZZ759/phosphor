@echo off
setlocal
rem Gracefully stops ONLY the phosphor-server.exe in this script directory (flushing state and restoring OLED display),
rem falling back to taskkill /T /F on matching PIDs if it does not exit within a few seconds.

set "TV_DIR=%~dp0"
if "%TV_DIR:~-1%"=="\" set "TV_DIR=%TV_DIR:~0,-1%"
set "TV_EXE=%TV_DIR%\phosphor-server.exe"
set "TV_PORT=7878"

for /f "usebackq delims=" %%p in (`powershell -NoProfile -Command "$c = Join-Path $env:TV_DIR 'config.json'; if (Test-Path -LiteralPath $c) { try { $j = Get-Content -LiteralPath $c -Raw | ConvertFrom-Json; if ($j.port -ge 1 -and $j.port -le 65535) { [int]$j.port } } catch {} }"`) do set "TV_PORT=%%p"

echo Requesting graceful TV shutdown on port %TV_PORT%...
curl.exe -s -m 4 -X POST http://127.0.0.1:%TV_PORT%/api/shutdown >nul 2>&1

rem Wait up to 4 seconds for phosphor-server.exe in this directory to exit
for /l %%i in (1,1,4) do (
  powershell -NoProfile -Command "$p = Get-CimInstance Win32_Process -Filter \"Name='phosphor-server.exe'\" -ErrorAction SilentlyContinue | Where-Object { $_.ExecutablePath -and ([string]::Equals($_.ExecutablePath, $env:TV_EXE, [System.StringComparison]::OrdinalIgnoreCase)) }; if ($p) { exit 0 } else { exit 1 }" >nul 2>&1
  if errorlevel 1 goto :stopped
  timeout /t 1 /nobreak >nul
)

echo Graceful shutdown timed out; forcing stop for %TV_EXE%...
for /f "usebackq delims=" %%p in (`powershell -NoProfile -Command "Get-CimInstance Win32_Process -Filter \"Name='phosphor-server.exe'\" -ErrorAction SilentlyContinue | Where-Object { $_.ExecutablePath -and ([string]::Equals($_.ExecutablePath, $env:TV_EXE, [System.StringComparison]::OrdinalIgnoreCase)) } | ForEach-Object { $_.ProcessId }"`) do (
  taskkill /PID %%p /T /F >nul 2>&1
)

:stopped
echo Phosphor stopped.
echo Note: Task Scheduler "Phosphor server (keep running)" automatically restarts the server every 5 minutes unless disabled.
timeout /t 3 >nul
