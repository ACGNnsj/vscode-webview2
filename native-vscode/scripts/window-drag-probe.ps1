# Place the native-vscode windows side by side, bring the source window to the front,
# and perform a real OS-level drag with SendInput. The source window must be topmost,
# otherwise the synthesized input lands on whatever process covers those coordinates.
param(
  [string]$Title = 'native-vscode',
  [int]$SourceX = 205,
  [int]$SourceY = 173,
  [int]$TargetX = 1020,
  [int]$TargetY = 280
)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public class D2 {
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int ht, bool repaint);
  [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT p);
  [DllImport("user32.dll")] public static extern int GetWindowThreadProcessId(IntPtr h, out int pid);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll", SetLastError=true)] public static extern uint SendInput(uint n, INPUT[] inputs, int size);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public InputUnion U; }
  [StructLayout(LayoutKind.Explicit)] public struct InputUnion { [FieldOffset(0)] public MOUSEINPUT mi; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  public const uint MOVE = 0x0001, ABS = 0x8000, LDOWN = 0x0002, LUP = 0x0004;
  public static void MoveTo(int x, int y) {
    int vx = GetSystemMetrics(76), vy = GetSystemMetrics(77), vw = GetSystemMetrics(78), vh = GetSystemMetrics(79);
    int nx = (int)(((double)(x - vx) / vw) * 65535.0);
    int ny = (int)(((double)(y - vy) / vh) * 65535.0);
    INPUT[] inp = new INPUT[1];
    inp[0].type = 0;
    inp[0].U.mi.dx = nx; inp[0].U.mi.dy = ny; inp[0].U.mi.dwFlags = MOVE | ABS;
    SendInput(1, inp, Marshal.SizeOf(typeof(INPUT)));
  }
  public static void Button(uint flags) {
    INPUT[] inp = new INPUT[1];
    inp[0].type = 0;
    inp[0].U.mi.dwFlags = flags;
    SendInput(1, inp, Marshal.SizeOf(typeof(INPUT)));
  }
}
'@
$windows = New-Object System.Collections.ArrayList
$cb = [D2+EnumProc]{
  param($h, $p)
  if ([D2]::IsWindowVisible($h)) {
    $sb = New-Object System.Text.StringBuilder 256
    [void][D2]::GetWindowText($h, $sb, 256)
    if ($sb.ToString() -eq $Title) {
      $pid2 = 0; [void][D2]::GetWindowThreadProcessId($h, [ref]$pid2)
      [void]$windows.Add([pscustomobject]@{ H = $h; Pid = $pid2 })
    }
  }
  return $true
}
[void][D2]::EnumWindows($cb, [IntPtr]::Zero)
Write-Host ('WINDOWS ' + $windows.Count)
if ($windows.Count -lt 2) { Write-Host 'NEED_TWO_WINDOWS'; exit 2 }
$src = $windows[0]; $dst = $windows[1]
$TOPMOST = [IntPtr](-1); $NOTOPMOST = [IntPtr](-2); $FLAGS = 0x2 -bor 0x1 -bor 0x40
[void][D2]::ShowWindow($src.H, 9); [void][D2]::ShowWindow($dst.H, 9)
[void][D2]::SetWindowPos($src.H, $TOPMOST, 0, 0, 0, 0, $FLAGS)
[void][D2]::SetWindowPos($dst.H, $TOPMOST, 0, 0, 0, 0, $FLAGS)
[void][D2]::MoveWindow($src.H, 40, 40, 680, 520, $true)
[void][D2]::MoveWindow($dst.H, 700, 40, 640, 480, $true)
[void][D2]::BringWindowToTop($src.H)
[void][D2]::SetForegroundWindow($src.H)
Start-Sleep -Milliseconds 700
[void][D2]::SetCursorPos($SourceX, $SourceY)
Start-Sleep -Milliseconds 200
[D2]::MoveTo($SourceX, $SourceY)
Start-Sleep -Milliseconds 150
[D2]::Button([D2]::LDOWN)
Start-Sleep -Milliseconds 250
for ($i = 1; $i -le 12; $i++) {
  $x = [int]($SourceX + ($TargetX - $SourceX) * $i / 12); $y = [int]($SourceY + ($TargetY - $SourceY) * $i / 12)
  [D2]::MoveTo($x, $y)
  Start-Sleep -Milliseconds 60
}
Start-Sleep -Milliseconds 250
[D2]::Button([D2]::LUP)
Start-Sleep -Milliseconds 900
[void][D2]::SetWindowPos($src.H, $NOTOPMOST, 0, 0, 0, 0, $FLAGS)
[void][D2]::SetWindowPos($dst.H, $NOTOPMOST, 0, 0, 0, 0, $FLAGS)
Write-Host 'DRAG_DONE'