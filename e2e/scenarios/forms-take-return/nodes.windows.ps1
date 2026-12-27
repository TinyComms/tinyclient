# Every control of a process's windows, as UI Automation names them, one JSON object a line.
param([Parameter(Mandatory)][int]$ProcessId)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type 'using System.Runtime.InteropServices; public static class Dpi { [DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); }'
[Dpi]::SetProcessDPIAware() | Out-Null
$ui = [System.Windows.Automation.AutomationElement]
$mine = New-Object System.Windows.Automation.PropertyCondition($ui::ProcessIdProperty, $ProcessId)
foreach ($window in $ui::RootElement.FindAll('Children', $mine)) {
    foreach ($node in $window.FindAll('Descendants', [System.Windows.Automation.Condition]::TrueCondition)) {
        try { $now = $node.Current; $at = $now.BoundingRectangle } catch { continue }
        if ($at.IsEmpty) { continue }
        [ordered]@{
            name = $now.Name; role = $now.ControlType.ProgrammaticName -replace '^ControlType\.', ''; focus = $now.HasKeyboardFocus
            x = [int]($at.X + $at.Width / 2); y = [int]($at.Y + $at.Height / 2)
        } | ConvertTo-Json -Compress
    }
}
