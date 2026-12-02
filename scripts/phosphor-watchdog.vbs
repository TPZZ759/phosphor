' Keeps the Phosphor server running: started at logon (HKCU Run + Task Scheduler "Phosphor server (at logon)")
' and every 5 minutes by Task Scheduler ("Phosphor server (keep running)").
' Scoped strictly to phosphor-server.exe in this script directory (never touches test servers),
' terminates hung process trees via taskkill /T /F, logs watchdog events to data\watchdog.log,
' rotates data\server-rs.log only when the server is stopped, and auto-rolls back to
' phosphor-server.exe.bak if 3 restarts occur within 5 minutes.
Set sh = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
dataDir = dir & "\data"
If Not fso.FolderExists(dataDir) Then
  On Error Resume Next
  fso.CreateFolder dataDir
  On Error GoTo 0
End If

exePath          = dir & "\phosphor-server.exe"
bakExePath       = dir & "\phosphor-server.exe.bak"
badExePath       = dir & "\phosphor-server.exe.failed"
logFile          = dataDir & "\server-rs.log"
logBak           = dataDir & "\server-rs.log.1"
watchdogLog      = dataDir & "\watchdog.log"
watchdogLogBak   = dataDir & "\watchdog.log.1"
lockFile         = dataDir & "\starting.lock"
restartStateFile = dataDir & "\watchdog-restarts.txt"
port             = ReadPort()

Function ReadPort()
  ReadPort = 7878
  cfgPath = dir & "\config.json"
  If Not fso.FileExists(cfgPath) Then Exit Function
  On Error Resume Next
  Set ts = fso.OpenTextFile(cfgPath, 1, False)
  txt = ts.ReadAll
  ts.Close
  Set re = New RegExp
  re.Pattern = """port""\s*:\s*(\d+)"
  re.IgnoreCase = True
  Set m = re.Execute(txt)
  If m.Count > 0 Then
    p = CLng(m(0).SubMatches(0))
    If p >= 1 And p <= 65535 Then ReadPort = p
  End If
  On Error GoTo 0
End Function

Function IsDeploying()
  IsDeploying = False
  If fso.FileExists(dataDir & "\deploying") Then
    On Error Resume Next
    If DateDiff("n", fso.GetFile(dataDir & "\deploying").DateLastModified, Now) < 10 Then IsDeploying = True
    On Error GoTo 0
  End If
End Function

Function IsStartingLocked()
  IsStartingLocked = False
  If fso.FileExists(lockFile) Then
    On Error Resume Next
    If DateDiff("s", fso.GetFile(lockFile).DateLastModified, Now) < 15 Then IsStartingLocked = True
    On Error GoTo 0
  End If
End Function

Sub TouchStartLock()
  On Error Resume Next
  Set ts = fso.OpenTextFile(lockFile, 2, True)
  ts.WriteLine Now
  ts.Close
  On Error GoTo 0
End Sub

Function Up(timeoutMs)
  Up = False
  On Error Resume Next
  Set http = CreateObject("MSXML2.ServerXMLHTTP.6.0")
  http.setTimeouts timeoutMs, timeoutMs, timeoutMs, timeoutMs
  http.open "GET", "http://127.0.0.1:" & port & "/api/status", False
  http.send
  If Err.Number = 0 Then
    If http.status = 200 Or http.status = 503 Then Up = True
  End If
  On Error GoTo 0
End Function

Function GetScopedServerPids()
  Dim pids()
  count = 0
  On Error Resume Next
  Set wmi = GetObject("winmgmts:\\.\root\cimv2")
  Set procs = wmi.ExecQuery("select ProcessId, ExecutablePath from Win32_Process where Name='phosphor-server.exe'")
  target = LCase(exePath)
  For Each p In procs
    If Not IsNull(p.ExecutablePath) Then
      If LCase(p.ExecutablePath) = target Then
        ReDim Preserve pids(count)
        pids(count) = CLng(p.ProcessId)
        count = count + 1
      End If
    End If
  Next
  On Error GoTo 0
  If count = 0 Then
    GetScopedServerPids = Array()
  Else
    GetScopedServerPids = pids
  End If
End Function

Function ServerProcessCount()
  pids = GetScopedServerPids()
  ServerProcessCount = UBound(pids) - LBound(pids) + 1
End Function

Sub AppendWatchdogLog(msg)
  On Error Resume Next
  If fso.FileExists(watchdogLog) Then
    If fso.GetFile(watchdogLog).Size > 5242880 Then
      If fso.FileExists(watchdogLogBak) Then fso.DeleteFile watchdogLogBak, True
      fso.MoveFile watchdogLog, watchdogLogBak
    End If
  End If
  Set ts = fso.OpenTextFile(watchdogLog, 8, True)
  ts.WriteLine "[" & Now & "] [watchdog] " & msg
  ts.Close
  On Error GoTo 0
End Sub

Sub RotateServerLogIfStopped()
  If ServerProcessCount() > 0 Then Exit Sub
  On Error Resume Next
  If fso.FileExists(logFile) Then
    If fso.GetFile(logFile).Size > 10485760 Then
      If fso.FileExists(logBak) Then fso.DeleteFile logBak, True
      fso.MoveFile logFile, logBak
      If Err.Number = 0 Then
        AppendWatchdogLog "Rotated server-rs.log (>10 MB) while server was stopped."
      End If
    End If
  End If
  On Error GoTo 0
End Sub

Sub RecordRestartAndMaybeRollback()
  On Error Resume Next
  nowSec = DateDiff("s", #1970-01-01 00:00:00#, Now)
  Dim kept()
  keptCount = 0

  If fso.FileExists(restartStateFile) Then
    Set ts = fso.OpenTextFile(restartStateFile, 1, False)
    Do While Not ts.AtEndOfStream
      line = Trim(ts.ReadLine)
      If IsNumeric(line) Then
        prevSec = CDbl(line)
        delta = nowSec - prevSec
        If delta >= 0 And delta <= 300 Then
          ReDim Preserve kept(keptCount)
          kept(keptCount) = prevSec
          keptCount = keptCount + 1
        End If
      End If
    Loop
    ts.Close
  End If

  ReDim Preserve kept(keptCount)
  kept(keptCount) = nowSec
  keptCount = keptCount + 1

  If keptCount >= 3 And fso.FileExists(bakExePath) Then
    AppendWatchdogLog "Crash loop detected (" & keptCount & " restarts within 5 minutes); rolling back phosphor-server.exe from phosphor-server.exe.bak."
    Err.Clear
    If fso.FileExists(badExePath) Then fso.DeleteFile badExePath, True
    If fso.FileExists(exePath) Then fso.MoveFile exePath, badExePath
    fso.MoveFile bakExePath, exePath
    If Err.Number = 0 Then
      AppendWatchdogLog "Rollback succeeded: restored phosphor-server.exe from phosphor-server.exe.bak."
      If fso.FileExists(restartStateFile) Then fso.DeleteFile restartStateFile, True
    Else
      AppendWatchdogLog "Rollback failed (" & Err.Description & "); continuing with existing binary."
    End If
    On Error GoTo 0
    Exit Sub
  End If

  Set outTs = fso.OpenTextFile(restartStateFile, 2, True)
  For i = 0 To keptCount - 1
    outTs.WriteLine kept(i)
  Next
  outTs.Close
  On Error GoTo 0
End Sub

Sub LaunchDetached(reason)
  If Not fso.FileExists(exePath) And Not fso.FileExists(bakExePath) Then Exit Sub
  RecordRestartAndMaybeRollback
  If Not fso.FileExists(exePath) Then Exit Sub
  RotateServerLogIfStopped
  TouchStartLock
  If Len(reason) > 0 Then AppendWatchdogLog reason
  cmd = "cmd.exe /c """"" & exePath & """ >> """ & logFile & """ 2>&1"""

  ' Spawn fully detached via WMI Win32_Process.Create so Task Scheduler job limits never kill phosphor-server.exe
  launched = False
  On Error Resume Next
  Set wmi = GetObject("winmgmts:\\.\root\cimv2")
  Set startup = wmi.Get("Win32_ProcessStartup").SpawnInstance_
  startup.ShowWindow = 0
  Set procClass = wmi.Get("Win32_Process")
  pid = 0
  rc = procClass.Create(cmd, dir, startup, pid)
  If Err.Number = 0 And rc = 0 Then launched = True
  On Error GoTo 0

  If Not launched Then
    sh.CurrentDirectory = dir
    sh.Run cmd, 0, False
  End If
End Sub

Sub TerminateHungTrees(pids)
  On Error Resume Next
  For Each pid In pids
    sh.Run "taskkill /PID " & pid & " /T /F", 0, True
  Next
  On Error GoTo 0
End Sub

If IsDeploying() Then WScript.Quit

' Cold-start fast-path: if scoped phosphor-server.exe is NOT running at all (fresh boot or crash),
' launch it immediately (~100ms) without waiting on TCP connection-refused retries.
If ServerProcessCount() = 0 Then
  If IsStartingLocked() Then WScript.Quit
  LaunchDetached "Starting phosphor-server.exe (not running)."
  WScript.Quit
End If

' Fast-path: scoped server process exists and is answering HTTP (200 ready or 503 loading catalog)
If Up(1500) Then WScript.Quit

' Process exists but didn't answer HTTP: wait across 3 checks (~15s) before treating it as hung
For attempt = 1 To 3
  WScript.Sleep 5000
  If IsDeploying() Then WScript.Quit
  If Up(2000) Then WScript.Quit
  If ServerProcessCount() = 0 Then
    If Not IsStartingLocked() Then LaunchDetached "Starting phosphor-server.exe after exit during health check."
    WScript.Quit
  End If
Next

' Still unresponsive after 3 checks across 15s: kill hung process tree(s) and relaunch
pids = GetScopedServerPids()
If UBound(pids) >= LBound(pids) Then
  AppendWatchdogLog "phosphor-server.exe unresponsive across 3 checks (15s); terminating hung process tree(s)."
  TerminateHungTrees pids
  WScript.Sleep 1500
End If

LaunchDetached "Relaunching phosphor-server.exe after hang recovery."
