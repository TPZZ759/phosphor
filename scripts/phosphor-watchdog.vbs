' Keeps the Phosphor server running: started at logon (HKCU Run + Task Scheduler "Phosphor server (at logon)")
' and every 5 minutes by Task Scheduler ("Phosphor server (keep running)").
' Instant cold-start when phosphor-server.exe is not running (<100ms, zero sleep), detached via WMI so
' Task Scheduler never terminates it, race-guarded via data\starting.lock, recovers hung servers
' after 3 consecutive failed health checks across 15s, and rotates data\server-rs.log when > 10 MB.
Set sh = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
logFile  = dir & "\data\server-rs.log"
logBak   = dir & "\data\server-rs.log.1"
lockFile = dir & "\data\starting.lock"

Function IsDeploying()
  IsDeploying = False
  If fso.FileExists(dir & "\data\deploying") Then
    On Error Resume Next
    If DateDiff("n", fso.GetFile(dir & "\data\deploying").DateLastModified, Now) < 10 Then IsDeploying = True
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
  http.open "GET", "http://127.0.0.1:7878/api/status", False
  http.send
  If Err.Number = 0 Then
    If http.status = 200 Or http.status = 503 Then Up = True
  End If
  On Error GoTo 0
End Function

Function ServerProcessCount()
  ServerProcessCount = 0
  On Error Resume Next
  Set wmi = GetObject("winmgmts:\\.\root\cimv2")
  ServerProcessCount = wmi.ExecQuery("select ProcessId from Win32_Process where Name='phosphor-server.exe'").Count
  On Error GoTo 0
End Function

Sub RotateLogIfLarge()
  On Error Resume Next
  If fso.FileExists(logFile) Then
    If fso.GetFile(logFile).Size > 10485760 Then
      If fso.FileExists(logBak) Then fso.DeleteFile logBak, True
      fso.MoveFile logFile, logBak
    End If
  End If
  On Error GoTo 0
End Sub

Sub AppendWatchdogLog(msg)
  On Error Resume Next
  Set ts = fso.OpenTextFile(logFile, 8, True)
  ts.WriteLine "[" & Now & "] [watchdog] " & msg
  ts.Close
  On Error GoTo 0
End Sub

Sub LaunchDetached()
  exe = dir & "\phosphor-server.exe"
  If Not fso.FileExists(exe) Then Exit Sub
  RotateLogIfLarge
  TouchStartLock
  cmd = "cmd.exe /c """"" & exe & """ >> """ & logFile & """ 2>&1"""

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

If IsDeploying() Then WScript.Quit

' Cold-start fast-path: if phosphor-server.exe is NOT running at all (fresh boot or crash),
' launch it immediately (~100ms) without waiting on TCP connection-refused retries!
If ServerProcessCount() = 0 Then
  If IsStartingLocked() Then WScript.Quit
  LaunchDetached
  WScript.Quit
End If

' Fast-path: server process exists and is answering HTTP (200 ready or 503 loading catalog)
If Up(1500) Then
  RotateLogIfLarge
  WScript.Quit
End If

' Process exists but didn't answer HTTP: wait across 3 checks (~15s) before treating it as hung
For attempt = 1 To 3
  WScript.Sleep 5000
  If IsDeploying() Then WScript.Quit
  If Up(2000) Then WScript.Quit
  If ServerProcessCount() = 0 Then
    If Not IsStartingLocked() Then LaunchDetached
    WScript.Quit
  End If
Next

' Still unresponsive after 3 checks across 15s: terminate hung phosphor-server.exe and relaunch
Set wmi = GetObject("winmgmts:\\.\root\cimv2")
Set procs = wmi.ExecQuery("select * from Win32_Process where Name='phosphor-server.exe'")
If procs.Count > 0 Then
  AppendWatchdogLog "phosphor-server.exe unresponsive across 3 checks (15s); terminating hung process."
  On Error Resume Next
  For Each p In procs
    p.Terminate()
  Next
  On Error GoTo 0
  WScript.Sleep 1500
End If

LaunchDetached
