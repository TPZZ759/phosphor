' Starts the Phosphor server via tv-watchdog.vbs if it isn't running, then opens the app window.
' Delegates all server startup, locking, log rotation, and crash-loop protection to tv-watchdog.vbs.
Set sh = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
watchdog = dir & "\tv-watchdog.vbs"
port = ReadPort()
baseUrl = "http://127.0.0.1:" & port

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
  If fso.FileExists(dir & "\data\deploying") Then
    On Error Resume Next
    If DateDiff("n", fso.GetFile(dir & "\data\deploying").DateLastModified, Now) < 10 Then IsDeploying = True
    On Error GoTo 0
  End If
End Function

Function Up()
  Up = False
  On Error Resume Next
  Set http = CreateObject("MSXML2.ServerXMLHTTP.6.0")
  http.setTimeouts 1000, 1000, 1500, 1500
  http.open "GET", baseUrl & "/api/status", False
  http.send
  If Err.Number = 0 Then
    If http.status = 200 Or http.status = 503 Then Up = True
  End If
  On Error GoTo 0
End Function

' If an idle deploy is mid-swap, wait up to 15s for it to finish instead of racing it
waited = 0
Do While IsDeploying() And waited < 15
  WScript.Sleep 1000
  waited = waited + 1
Loop

If Not Up() And Not IsDeploying() Then
  If fso.FileExists(watchdog) Then
    wscriptExe = sh.ExpandEnvironmentStrings("%SystemRoot%") & "\System32\wscript.exe"
    sh.CurrentDirectory = dir
    sh.Run """" & wscriptExe & """ """ & watchdog & """", 0, False
    ' Wait up to 15s for the server started by tv-watchdog.vbs to answer before opening the window
    For i = 1 To 30
      WScript.Sleep 500
      If Up() Then Exit For
    Next
  End If
End If

edge = sh.ExpandEnvironmentStrings("%ProgramFiles(x86)%") & "\Microsoft\Edge\Application\msedge.exe"
If Not fso.FileExists(edge) Then edge = sh.ExpandEnvironmentStrings("%ProgramFiles%") & "\Microsoft\Edge\Application\msedge.exe"
If fso.FileExists(dir & "\phosphor-shell.exe") Then
  sh.Run """" & dir & "\phosphor-shell.exe""", 1, False
ElseIf fso.FileExists(edge) Then
  sh.Run """" & edge & """ --app=" & baseUrl & " --start-maximized", 1, False
Else
  sh.Run baseUrl, 1, False
End If
