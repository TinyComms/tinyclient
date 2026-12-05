# What Windows still lists for one app's notifications, newest first: one JSON object a line, with
# each toast's tag and the XML it was posted with. drive.py calls this; the lab never does. It
# takes Windows PowerShell 5.1 (powershell.exe), which reads WinRT this way; PowerShell 7 does not.
param(
    [Parameter(Mandatory)][string]$AppId,
    [Parameter(Mandatory)][string]$Out
)
$ErrorActionPreference = 'Stop'
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
[void][Windows.UI.Notifications.ToastNotification, Windows.UI.Notifications, ContentType = WindowsRuntime]
[void][Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]
$lines = @()
foreach ($toast in [Windows.UI.Notifications.ToastNotificationManager]::History.GetHistory($AppId)) {
    $lines += (@{ tag = $toast.Tag; xml = $toast.Content.GetXml() } | ConvertTo-Json -Compress)
}
[IO.File]::WriteAllLines($Out, [string[]]$lines, (New-Object System.Text.UTF8Encoding($false)))
