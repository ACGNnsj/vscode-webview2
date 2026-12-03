# Window-to-window drag probe for the native-vscode host.
param(
  [string]$Title = 'native-vscode',
  [switch]$OpenSecond,
  [int]$SourceX = 0,
  [int]$SourceY = 0,
  [int]$TargetX = 0,
  [int]$TargetY = 0,
  [switch]$Click
)

$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public class Native {
    public delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern int GetWindowTextLength(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr hwnd, System.Text.StringBuilder text, int count);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr hwnd, int x, int y, int width, int height, bool repaint);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT point);
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    public static string Cursor() { POINT p; GetCursorPos(out p); return p.X + "," + p.Y; }
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    public const uint MOVE = 0x0001, LEFTDOWN = 0x0002, LEFTUP = 0x0004;
    public static List<IntPtr> FindWindows(string title) {
        var found = new List<IntPtr>();
        EnumWindows(delegate(IntPtr hwnd, IntPtr lParam) {
            if (!IsWindowVisible(hwnd)) return true;
            int length = GetWindowTextLength(hwnd);
            if (length == 0) return true;
            var text = new System.Text.StringBuilder(length + 1);
            GetWindowText(hwnd, text, text.Capacity);
            if (text.ToString() == title) found.Add(hwnd);
            return true;
        }, IntPtr.Zero);
        return found;
    }
    public static string Rect(IntPtr hwnd) {
        RECT rect;
        GetWindowRect(hwnd, out rect);
        return rect.Left + "," + rect.Top + "," + rect.Right + "," + rect.Bottom;
    }
    public static void KeyDown(byte key) { keybd_event(key, 0, 0, UIntPtr.Zero); }
    public static void KeyUp(byte key) { keybd_event(key, 0, 2, UIntPtr.Zero); }
    public static void MoveTo(int x, int y) { SetCursorPos(x, y); mouse_event(MOVE, 0, 0, 0, UIntPtr.Zero); }
    public static void Button(uint flags) { mouse_event(flags, 0, 0, 0, UIntPtr.Zero); }
}
'@

function Write-Log($message) { Write-Output ("PROBE " + $message) }

$windows = [Native]::FindWindows($Title)
Write-Log ("windows " + $windows.Count)

if ($OpenSecond) {
    [Native]::SetForegroundWindow($windows[0]) | Out-Null
    Start-Sleep -Milliseconds 500
    [Native]::KeyDown(0x11)
    [Native]::KeyDown(0x10)
    [Native]::KeyDown(0x4E)
    Start-Sleep -Milliseconds 80
    [Native]::KeyUp(0x4E)
    [Native]::KeyUp(0x10)
    [Native]::KeyUp(0x11)
    Start-Sleep -Seconds 4
    $windows = [Native]::FindWindows($Title)
    Write-Log ("windows after new " + $windows.Count)
    if ($windows.Count -ge 2) {
        [Native]::MoveWindow($windows[0], 40, 40, 640, 480, $true) | Out-Null
        [Native]::MoveWindow($windows[1], 700, 40, 640, 480, $true) | Out-Null
        Start-Sleep -Milliseconds 700
    }
}
if ($windows.Count -ge 2) {
    [Native]::MoveWindow($windows[0], 40, 40, 640, 480, $true) | Out-Null
    [Native]::MoveWindow($windows[1], 700, 40, 640, 480, $true) | Out-Null
    Start-Sleep -Milliseconds 700
}
foreach ($handle in $windows) { Write-Log ("window " + $handle + " rect " + [Native]::Rect($handle)) }

if ($Click -and $SourceX -gt 0) {
    [Native]::SetCursorPos($SourceX, $SourceY) | Out-Null
    Start-Sleep -Milliseconds 300
    [Native]::Button([Native]::LEFTDOWN)
    Start-Sleep -Milliseconds 200
    [Native]::Button([Native]::LEFTUP)
    Start-Sleep -Milliseconds 500
    Write-Log ("click at " + $SourceX + "," + $SourceY)
}

if ($SourceX -gt 0 -and $TargetX -gt 0) {
    Write-Log ("cursor before " + [Native]::Cursor())
    [Native]::SetCursorPos($SourceX, $SourceY) | Out-Null
    Start-Sleep -Milliseconds 300
    [Native]::Button([Native]::LEFTDOWN)
    Start-Sleep -Milliseconds 300
    for ($i = 0; $i -lt 6; $i++) { [Native]::MoveTo($SourceX + 4, $SourceY + 4); Start-Sleep -Milliseconds 60 }
    Start-Sleep -Milliseconds 300
    for ($i = 1; $i -le 20; $i++) {
        $x = [int]($SourceX + ($TargetX - $SourceX) * $i / 20)
        $y = [int]($SourceY + ($TargetY - $SourceY) * $i / 20)
        [Native]::MoveTo($x, $y)
        Start-Sleep -Milliseconds 60
    }
    Start-Sleep -Milliseconds 400
    [Native]::Button([Native]::LEFTUP)
    Start-Sleep -Milliseconds 800
    Write-Log ("cursor after " + [Native]::Cursor())
    Write-Log "drag done"
}