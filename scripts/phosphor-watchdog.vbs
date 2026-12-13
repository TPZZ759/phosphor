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
stagedExePath    = dir & "\phosphor-server.exe.new"
bakExePath       = dir & "\phosphor-server.exe.bak"
badExePath       = dir & "\phosphor-server.exe.failed"
deployingFile    = dataDir & "\deploying"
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
  If fso.FileExists(deployingFile) Then
    On Error Resume Next
    If DateDiff("n", fso.GetFile(deployingFile).DateLastModified, Now) < 10 Then IsDeploying = True
    On Error GoTo 0
  End If
End Function

Function HttpGetJsonText(url, timeoutMs)
  HttpGetJsonText = ""
  On Error Resume Next
  Set http = CreateObject("MSXML2.ServerXMLHTTP.6.0")
  http.setTimeouts timeoutMs, timeoutMs, timeoutMs, timeoutMs
  http.open "GET", url, False
  http.send
  If Err.Number = 0 Then
    If http.status = 200 Then HttpGetJsonText = http.responseText
  End If
  On Error GoTo 0
End Function

Function JsonHasFlagTrue(txt, key)
  JsonHasFlagTrue = False
  If Len(txt) = 0 Then Exit Function
  On Error Resume Next
  Set re = New RegExp
  re.Pattern = """" & key & """\s*:\s*true\b"
  re.IgnoreCase = True
  JsonHasFlagTrue = re.Test(txt)
  On Error GoTo 0
End Function

Function IsPlaybackIdle()
  IsPlaybackIdle = False
  statusTxt = HttpGetJsonText("http://127.0.0.1:" & port & "/api/status", 3000)
  If Len(statusTxt) = 0 Then Exit Function
  statsTxt = HttpGetJsonText("http://127.0.0.1:" & port & "/api/streamstats", 3000)
  If Len(statsTxt) = 0 Then Exit Function

  If Not JsonHasFlagTrue(statusTxt, "ready") Then Exit Function
  If JsonHasFlagTrue(statusTxt, "streaming") Then Exit Function
  If JsonHasFlagTrue(statusTxt, "proPlayer") Then Exit Function
  If JsonHasFlagTrue(statusTxt, "recording") Then Exit Function
  If JsonHasFlagTrue(statusTxt, "shellPlaying") Then Exit Function

  If JsonHasFlagTrue(statsTxt, "active") Then Exit Function

  On Error Resume Next
  Set re = New RegExp
  re.Pattern = """spool""\s*:\s*null\b"
  re.IgnoreCase = True
  spoolNull = re.Test(statsTxt)
  On Error GoTo 0
  If Not spoolNull Then Exit Function

  IsPlaybackIdle = True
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

Sub KillScopedServerPids(pids)
  On Error Resume Next
  For Each pid In pids
    sh.Run "taskkill /PID " & pid & " /T /F", 0, True
  Next
  On Error GoTo 0
End Sub

Sub TerminateHungTrees(pids)
  KillScopedServerPids pids
End Sub

Function PromoteStagedExe()
  PromoteStagedExe = False
  If Not fso.FileExists(stagedExePath) Then Exit Function
  On Error Resume Next
  stagedSize = fso.GetFile(stagedExePath).Size
  If Err.Number <> 0 Or stagedSize <= 1000000 Then
    On Error GoTo 0
    Exit Function
  End If
  On Error GoTo 0
  If IsDeploying() Then Exit Function

  serverUp = (ServerProcessCount() > 0)
  If serverUp Then
    If Not IsPlaybackIdle() Then Exit Function
  End If

  On Error Resume Next
  Set depTs = fso.OpenTextFile(deployingFile, 2, True)
  depTs.WriteLine Now
  depTs.Close
  On Error GoTo 0

  If serverUp Then
    On Error Resume Next
    Set http = CreateObject("MSXML2.ServerXMLHTTP.6.0")
    http.setTimeouts 5000, 5000, 5000, 5000
    http.open "POST", "http://127.0.0.1:" & port & "/api/shutdown", False
    http.send ""
    On Error GoTo 0

    For i = 1 To 24
      pids = GetScopedServerPids()
      If UBound(pids) < LBound(pids) Then Exit For
      WScript.Sleep 500
    Next
    pids = GetScopedServerPids()
    If UBound(pids) >= LBound(pids) Then
      KillScopedServerPids pids
      WScript.Sleep 1000
    Else
      WScript.Sleep 300
    End If
  End If

  pids = GetScopedServerPids()
  If UBound(pids) >= LBound(pids) Then
    On Error Resume Next
    If fso.FileExists(deployingFile) Then fso.DeleteFile deployingFile, True
    On Error GoTo 0
    AppendWatchdogLog "[auto-deploy] aborted promotion: phosphor-server.exe still running after shutdown."
    Exit Function
  End If

  On Error Resume Next
  Err.Clear
  If fso.FileExists(exePath) Then
    fso.CopyFile exePath, bakExePath, True
  End If
  If Err.Number = 0 Then
    fso.CopyFile stagedExePath, exePath, True
  End If
  If Err.Number = 0 Then
    fso.DeleteFile stagedExePath, True
    If fso.FileExists(restartStateFile) Then fso.DeleteFile restartStateFile, True
    PromoteStagedExe = True
  Else
    AppendWatchdogLog "[auto-deploy] promotion failed (" & Err.Description & ")."
  End If
  Err.Clear
  If fso.FileExists(deployingFile) Then fso.DeleteFile deployingFile, True
  On Error GoTo 0

  If PromoteStagedExe Then
    If serverUp Then
      AppendWatchdogLog "[auto-deploy] promoted phosphor-server.exe.new while idle"
    Else
      AppendWatchdogLog "[auto-deploy] promoted phosphor-server.exe.new while server was stopped"
    End If
  End If
End Function

If IsDeploying() Then WScript.Quit

' Cold-start fast-path: if scoped phosphor-server.exe is NOT running at all (fresh boot or crash),
' promote any waiting staged binary safely, then launch immediately (~100ms).
If ServerProcessCount() = 0 Then
  If IsStartingLocked() Then WScript.Quit
  PromoteStagedExe
  LaunchDetached "Starting phosphor-server.exe (not running)."
  WScript.Quit
End If

' Fast-path: scoped server process exists and is answering HTTP (200 ready or 503 loading catalog)
If Up(1500) Then
  If PromoteStagedExe() Then
    LaunchDetached "Starting newly promoted phosphor-server.exe."
  End If
  WScript.Quit
End If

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
