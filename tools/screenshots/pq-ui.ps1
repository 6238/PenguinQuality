param(
    [Parameter(Mandatory)] [string]$Action,   # list | click | shot | place | type | scroll
    [Parameter(Mandatory)] [int]$ProcessId,
    [string]$Name = "",
    [string]$Out = "",
    [string]$Text = "",
    [int]$Nth = 0
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing
Add-Type @'
using System; using System.Runtime.InteropServices;
public class PqWin {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, int d, IntPtr e);
}
'@
[PqWin]::SetProcessDPIAware() | Out-Null
$p = Get-Process -Id $ProcessId
$h = $p.MainWindowHandle
$root = [Windows.Automation.AutomationElement]::FromHandle($h)

function Find-All {
    $cond = [Windows.Automation.Condition]::TrueCondition
    $root.FindAll([Windows.Automation.TreeScope]::Descendants, $cond)
}

switch ($Action) {
    'list' {
        foreach ($e in Find-All) { "{0} | {1}" -f $e.Current.ControlType.ProgrammaticName, $e.Current.Name }
    }
    'place' {
        # x,y,w,h in physical px via -Text "x,y,w,h"
        $v = $Text.Split(',') | % { [int]$_ }
        [PqWin]::SetWindowPos($h, [IntPtr]::Zero, $v[0], $v[1], $v[2], $v[3], 0x0004) | Out-Null
    }
    'click' {
        $matches = @(Find-All | ? { if ($Name.EndsWith('*')) { $_.Current.Name -like $Name } else { $_.Current.Name -eq $Name } })
        if ($matches.Count -le $Nth) { throw "no element named '$Name' (found $($matches.Count))" }
        $e = $matches[$Nth]
        $pat = $null
        if ($e.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$pat)) { $pat.Invoke() }
        elseif ($e.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pat)) { $pat.Toggle() }
        elseif ($e.TryGetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern, [ref]$pat)) { $pat.Select() }
        else {
            # fall back to a real mouse click at the element's center
            $r = $e.Current.BoundingRectangle
            [PqWin]::SetForegroundWindow($h) | Out-Null
            [PqWin]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2)) | Out-Null
            [PqWin]::mouse_event(0x2, 0, 0, 0, [IntPtr]::Zero); [PqWin]::mouse_event(0x4, 0, 0, 0, [IntPtr]::Zero)
        }
        "clicked $Name"
    }
    'type' {
        $e = @(Find-All | ? { $_.Current.ControlType -eq [Windows.Automation.ControlType]::Edit })[$Nth]
        $pat = $null
        if ($e.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pat)) { $pat.SetValue($Text); "typed" }
        else { throw "edit box has no ValuePattern" }
    }
    'keys' {
        # click into the Nth edit box with the mouse, select all, then type Text
        $e = @(Find-All | ? { $_.Current.ControlType -eq [Windows.Automation.ControlType]::Edit })[$Nth]
        $r = $e.Current.BoundingRectangle
        [PqWin]::SetForegroundWindow($h) | Out-Null
        Start-Sleep -Milliseconds 300
        [PqWin]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2)) | Out-Null
        [PqWin]::mouse_event(0x2, 0, 0, 0, [IntPtr]::Zero); [PqWin]::mouse_event(0x4, 0, 0, 0, [IntPtr]::Zero)
        Start-Sleep -Milliseconds 300
        Add-Type -AssemblyName System.Windows.Forms
        [System.Windows.Forms.SendKeys]::SendWait('^a')
        if ($Text -eq '') { [System.Windows.Forms.SendKeys]::SendWait('{BACKSPACE}') } else { [System.Windows.Forms.SendKeys]::SendWait($Text) }
        [System.Windows.Forms.SendKeys]::SendWait('{TAB}')
        "typed"
    }
    'scroll' {
        # Text = wheel clicks (negative = down) over the window center
        $r = New-Object PqWin+RECT; [PqWin]::GetWindowRect($h, [ref]$r) | Out-Null
        [PqWin]::SetForegroundWindow($h) | Out-Null
        [PqWin]::SetCursorPos([int](($r.L + $r.R) / 2), [int](($r.T + $r.B) / 2)) | Out-Null
        [PqWin]::mouse_event(0x800, 0, 0, [int]$Text * 120, [IntPtr]::Zero)
    }
    'shot' {
        $r = New-Object PqWin+RECT; [PqWin]::GetWindowRect($h, [ref]$r) | Out-Null
        $b = New-Object System.Drawing.Bitmap ($r.R - $r.L), ($r.B - $r.T)
        $g = [System.Drawing.Graphics]::FromImage($b)
        $dc = $g.GetHdc()
        [PqWin]::PrintWindow($h, $dc, 2) | Out-Null   # PW_RENDERFULLCONTENT: works when covered
        $g.ReleaseHdc($dc)
        $b.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
        "saved $Out"
    }
}
