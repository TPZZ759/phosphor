# Atomic idle-swap deployer with automatic rollback for Phosphor.
param(
  [string]$AppDir = $(if (Test-Path (Join-Path $PSScriptRoot 'phosphor-server.exe')) { $PSScriptRoot } else { (Resolve-Path (Join-Path $PSScriptRoot '..')).Path }),
  [string]$NewExe = (Join-Path $PSScriptRoot 'target\release\phosphor.exe')
)
$ErrorActionPreference = 'SilentlyContinue'
$root = $AppDir
$log = Join-Path $root 'data\deploy-idle.log'
$lock = Join-Path $root 'data\deploying'
$staged = Join-Path $root 'phosphor-server.exe.new'
$live = Join-Path $root 'phosphor-server.exe'
$bak = Join-Path $root 'phosphor-server.exe.bak'
$failed = Join-Path $root 'phosphor-server.exe.failed'

function Write-Log($m) {
  Add-Content -Path $log -Value ("[{0}] {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $m)
}

function Stop-ServerGracefully {
  try {
    Invoke-RestMethod -Uri 'http://127.0.0.1:7878/api/shutdown' -Method Post -ContentType 'application/json' -Body '{}' -TimeoutSec 3 | Out-Null
    Write-Log "Requested graceful /api/shutdown."
  } catch {
    Write-Log "Graceful /api/shutdown unavailable or server already stopped."
  }
  for ($w = 0; $w -lt 12; $w++) {
    if (-not (Get-Process -Name 'phosphor-server' -ErrorAction SilentlyContinue)) { return }
    Start-Sleep -Milliseconds 500
  }
  Write-Log "Graceful exit timed out; forcing phosphor-server stop."
  Get-Process -Name 'phosphor-server' -ErrorAction SilentlyContinue | Stop-Process -Force
  Start-Sleep -Milliseconds 500
}

function Start-ServerDetached {
  schtasks /run /tn "\Phosphor server (keep running)" | Out-Null
  Start-Sleep -Seconds 2
  if (-not (Get-Process -Name 'phosphor-server' -ErrorAction SilentlyContinue)) {
    Write-Log "Task Scheduler did not launch phosphor-server yet; starting detached via WMI."
    $cmd = "cmd /c `"`"$live`"`" >> data\server-rs.log 2>&1"
    Invoke-WmiMethod -Class Win32_Process -Name Create -ArgumentList @($cmd, $root) | Out-Null
  }
}

function Wait-ServerHealthy([int]$timeoutSecs) {
  $until = (Get-Date).AddSeconds($timeoutSecs)
  while ((Get-Date) -lt $until) {
    try {
      $resp = Invoke-WebRequest -Uri 'http://127.0.0.1:7878/api/status' -UseBasicParsing -TimeoutSec 2
      if ($resp.StatusCode -eq 200) {
        return ($resp.Content | ConvertFrom-Json)
      }
    } catch {
      $hr = $_.Exception.Response
      if ($hr -and [int]$hr.StatusCode -eq 503) {
        return @{ loading = $true }
      }
    }
    Start-Sleep -Seconds 1
  }
  return $null
}

if (-not (Test-Path $staged) -and $NewExe -and (Test-Path $NewExe)) {
  Copy-Item -Path $NewExe -Destination $staged -Force
  Write-Log "Staged $NewExe -> $staged."
}

if (-not (Test-Path $staged)) {
  Write-Log "No staged binary found; exiting."
  schtasks /delete /tn "\Phosphor deploy when idle" /f | Out-Null
  exit 0
}

Write-Log "Watcher started; waiting for active stream/mpv to finish..."
$idleCount = 0
$deadline = (Get-Date).AddHours(6)

while ((Get-Date) -lt $deadline) {
  $busy = $true
  try {
    $st = Invoke-RestMethod -Uri 'http://127.0.0.1:7878/api/status' -TimeoutSec 3
    $mpv = Invoke-RestMethod -Uri 'http://127.0.0.1:7878/api/mpv' -TimeoutSec 3
    if (-not $st.streaming -and -not $mpv.playing) {
      $busy = $false
    }
  } catch {
    # If server isn't responding, safe to deploy
    $busy = $false
  }

  if (-not $busy) {
    $idleCount++
    if ($idleCount -ge 2) {
      Write-Log "Idle confirmed (2 consecutive checks). Starting safe swap..."
      Set-Content -Path $lock -Value (Get-Date -Format 'o')

      Stop-ServerGracefully

      $hasBackup = $false
      if (Test-Path $live) {
        try {
          Copy-Item -Path $live -Destination $bak -Force
          $hasBackup = $true
          Write-Log "Saved rollback backup to phosphor-server.exe.bak."
        } catch {
          Write-Log "Warning: could not save phosphor-server.exe.bak before swap."
        }
      }

      $swapped = $false
      for ($i = 0; $i -lt 15; $i++) {
        try {
          Move-Item -Path $staged -Destination $live -Force
          $swapped = $true
          break
        } catch {
          Start-Sleep -Milliseconds 500
        }
      }

      Remove-Item -Path $lock -Force -ErrorAction SilentlyContinue

      if ($swapped) {
        Write-Log "Swapped phosphor-server.exe successfully. Starting and verifying health (15s timeout)..."
        Start-ServerDetached
        $ok = Wait-ServerHealthy 15
        if ($null -ne $ok) {
          if ($ok.loading) {
            Write-Log "Live server UP after swap (loading catalogue)."
          } else {
            Write-Log ("Live server UP after swap (movies={0}, series={1})." -f $ok.counts.movies, $ok.counts.series)
          }
        } else {
          Write-Log "ERROR: New phosphor-server.exe failed health check within 15s!"
          if ($hasBackup -and (Test-Path $bak)) {
            Write-Log "Rolling back to phosphor-server.exe.bak..."
            Set-Content -Path $lock -Value (Get-Date -Format 'o')
            Get-Process -Name 'phosphor-server' -ErrorAction SilentlyContinue | Stop-Process -Force
            Start-Sleep -Milliseconds 700
            try { Move-Item -Path $live -Destination $failed -Force } catch {}
            Copy-Item -Path $bak -Destination $live -Force
            Remove-Item -Path $lock -Force -ErrorAction SilentlyContinue
            Start-ServerDetached
            $rb = Wait-ServerHealthy 15
            if ($null -ne $rb) {
              Write-Log "Rollback succeeded: previous phosphor-server.exe is UP and healthy."
            } else {
              Write-Log "CRITICAL: Rollback server did not answer within 15s; watchdog will retry."
            }
          }
        }
      } else {
        Write-Log "ERROR: could not swap phosphor-server.exe after 15 retries. Restarting previous binary..."
        Start-ServerDetached
      }

      schtasks /delete /tn "\Phosphor deploy when idle" /f | Out-Null
      exit 0
    }
  } else {
    $idleCount = 0
  }
  Start-Sleep -Seconds 15
}

Write-Log "Timed out after 6 hours; exiting."
schtasks /delete /tn "\Phosphor deploy when idle" /f | Out-Null
