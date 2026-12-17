<#
  The tinyclient window's client area, for drive.py on Windows. GPUI has no UI Automation tree,
  so the driver works in client pixels: a shot of the client area alone (PrintWindow, so a
  covered window is read too), and a click or a key posted to the window as messages, so the
  cursor and focus stay with whoever is at the desk.

  window.ps1 -ProcessId <pid> -Action shot -Path out.bmp
  window.ps1 -ProcessId <pid> -Action click -X 120 -Y 340    # client pixels
  window.ps1 -ProcessId <pid> -Action escape
#>
param(
    [Parameter(Mandatory)][int]$ProcessId,
    [ValidateSet('shot', 'click', 'escape')][string]$Action,
    [string]$Path,
    [int]$X, [int]$Y,
    [string]$TypeAfter = '',
    [long]$WindowHandle = 0
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
if (-not ('TinyPhoneWin' -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class TinyPhoneWin {
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    public static IntPtr Find(uint want) {
        IntPtr found = IntPtr.Zero; long best = 0;
        EnumWindows((h, l) => {
            uint pid; GetWindowThreadProcessId(h, out pid);
            if (pid == want && IsWindowVisible(h)) {
                RECT r; GetWindowRect(h, out r);
                long area = (long)(r.R - r.L) * (r.B - r.T);
                if (area > best) { best = area; found = h; }
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@
}
[TinyPhoneWin]::SetProcessDPIAware() | Out-Null
$h = [TinyPhoneWin]::Find([uint32]$ProcessId)
if ($WindowHandle) {
    $h = [IntPtr]$WindowHandle
    [uint32]$owner = 0
    [TinyPhoneWin]::GetWindowThreadProcessId($h, [ref]$owner) | Out-Null
    if ($owner -ne $ProcessId) { throw "Window does not belong to the test app" }
}
if ($h -eq [IntPtr]::Zero) { throw "no visible window for pid $ProcessId" }
switch ($Action) {
    'shot' {
        $w = New-Object TinyPhoneWin+RECT; $c = New-Object TinyPhoneWin+RECT; $o = New-Object TinyPhoneWin+POINT
        [TinyPhoneWin]::GetWindowRect($h, [ref]$w) | Out-Null
        [TinyPhoneWin]::GetClientRect($h, [ref]$c) | Out-Null
        [TinyPhoneWin]::ClientToScreen($h, [ref]$o) | Out-Null
        $full = New-Object System.Drawing.Bitmap ($w.R - $w.L), ($w.B - $w.T)
        $g = [System.Drawing.Graphics]::FromImage($full)
        $dc = $g.GetHdc()
        # PW_RENDERFULLCONTENT (2) captures GPU-composited windows.
        [TinyPhoneWin]::PrintWindow($h, $dc, 2) | Out-Null
        $g.ReleaseHdc($dc); $g.Dispose()
        $area = New-Object System.Drawing.Rectangle ($o.X - $w.L), ($o.Y - $w.T), $c.R, $c.B
        $client = $full.Clone($area, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
        $client.Save($Path, [System.Drawing.Imaging.ImageFormat]::Bmp)
        $client.Dispose(); $full.Dispose()
    }
    'click' {
        $lp = [IntPtr](($Y -shl 16) -bor ($X -band 0xffff))
        [TinyPhoneWin]::PostMessage($h, 0x200, [IntPtr]::Zero, $lp) | Out-Null   # WM_MOUSEMOVE
        Start-Sleep -Milliseconds 120
        [TinyPhoneWin]::PostMessage($h, 0x201, [IntPtr]1, $lp) | Out-Null       # WM_LBUTTONDOWN
        Start-Sleep -Milliseconds 80
        [TinyPhoneWin]::PostMessage($h, 0x202, [IntPtr]::Zero, $lp) | Out-Null  # WM_LBUTTONUP
        foreach ($ch in $TypeAfter.ToCharArray()) {
            [TinyPhoneWin]::PostMessage($h, 0x102, [IntPtr]([int]$ch), [IntPtr]1) | Out-Null
            Start-Sleep -Milliseconds 25
        }
    }
    'escape' {
        [TinyPhoneWin]::PostMessage($h, 0x100, [IntPtr]0x1B, [IntPtr]0x00010001) | Out-Null   # WM_KEYDOWN
        Start-Sleep -Milliseconds 60
        [TinyPhoneWin]::PostMessage($h, 0x101, [IntPtr]0x1B, [IntPtr]0xC0010001) | Out-Null   # WM_KEYUP
    }
}
