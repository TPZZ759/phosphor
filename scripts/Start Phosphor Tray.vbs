' Launches the hidden Phosphor system tray companion (detached, no console window).
Set sh = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
cmd = "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File """ & dir & "\phosphor-tray.ps1"""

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
