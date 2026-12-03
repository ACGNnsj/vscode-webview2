# OLE drag probe for the native WebView2 host.
# Modes:
#   UriList - host starts DoDragDrop with a custom IDataObject exposing text/uri-list.
#   Files   - host starts DoDragDrop with a CF_HDROP payload (control case).
#   Web     - synthetic mouse drag between two screen points (source page starts the drag).
# Usage: pwsh -STA -File native-vscode/scripts/ole-probe.ps1 -Mode UriList -Title native-vscode
param(
  [ValidateSet('UriList', 'Files', 'Web')]
  [string]$Mode = 'UriList',
  [string]$Title = 'native-vscode',
  [string]$UriList = 'file:///C:/Windows/win.ini',
  [string]$FilePath = 'C:\Windows\win.ini',
  [int]$FromX = 0,
  [int]$FromY = 0,
  [int]$ToX = 0,
  [int]$ToY = 0
)

$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text;

public static class Native {
    [DllImport("user32.dll")] public static extern int RegisterClipboardFormatW(string name);
    [DllImport("ole32.dll")] public static extern int DoDragDrop([MarshalAs(UnmanagedType.Interface)] System.Runtime.InteropServices.ComTypes.IDataObject data, [MarshalAs(UnmanagedType.Interface)] IDropSourceNative source, int effects, out int effect);
    [DllImport("ole32.dll")] public static extern int OleGetClipboard(out System.Runtime.InteropServices.ComTypes.IDataObject dataObject);
    [DllImport("user32.dll")] public static extern bool OpenClipboard(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool EmptyClipboard();
    [DllImport("user32.dll")] public static extern IntPtr SetClipboardData(uint format, IntPtr data);
    [DllImport("user32.dll")] public static extern bool CloseClipboard();
    [DllImport("kernel32.dll")] public static extern int GetLastError();
    public static string SetUriListClipboard(string text) {
        int ole = OleInitialize(IntPtr.Zero);
        byte[] bytes = System.Text.Encoding.Unicode.GetBytes(text + "\u0000");
        IntPtr hmem = System.Runtime.InteropServices.Marshal.AllocHGlobal(bytes.Length);
        System.Runtime.InteropServices.Marshal.Copy(bytes, 0, hmem, bytes.Length);
        uint fmt = (uint)RegisterClipboardFormatW("text/uri-list");
        int ok = 0;
        int err = 0;
        for (int attempt = 0; attempt < 10; attempt++) {
            if (OpenClipboard(IntPtr.Zero)) { EmptyClipboard(); ok = (int)SetClipboardData(fmt, hmem); CloseClipboard(); break; }
            err = GetLastError();
            System.Threading.Thread.Sleep(120);
        }
        OleUninitialize();
        return "clipboard format=" + fmt + " set=" + (ok != 0 ? 1 : 0) + " lasterror=" + err + " ole-init=" + ole;
    }
    [DllImport("ole32.dll")] public static extern int RegisterDragDrop(IntPtr hwnd, [MarshalAs(UnmanagedType.Interface)] object target);
    [DllImport("ole32.dll")] public static extern int RevokeDragDrop(IntPtr hwnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern uint SendInput(uint count, INPUT[] inputs, int size);
    [DllImport("ole32.dll")] public static extern int GlobalFree(IntPtr h);

    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx, dy; public uint mouseData, dwFlags, time; public IntPtr dwExtraInfo; }
    [StructLayout(LayoutKind.Explicit)] public struct INPUTUNION { [FieldOffset(0)] public MOUSEINPUT mi; }
    [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public INPUTUNION U; }

    public const uint MOVE = 0x0001, LEFTDOWN = 0x0002, LEFTUP = 0x0004, ABSOLUTE = 0x8000;
    public static void Move(int x, int y) {
        var i = new INPUT { type = 0, U = new INPUTUNION { mi = new MOUSEINPUT { dx = x, dy = y, dwFlags = MOVE | ABSOLUTE } } };
        int w = GetSystemMetrics(0), h = GetSystemMetrics(1);
        i.U.mi.dx = (int)(x * 65535.0 / (w - 1)); i.U.mi.dy = (int)(y * 65535.0 / (h - 1));
        SendInput(1, new INPUT[] { i }, Marshal.SizeOf(typeof(INPUT)));
    }
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc proc, IntPtr lParam);
    [DllImport("user32.dll")] static extern int GetWindowTextLength(IntPtr hwnd);
    [DllImport("user32.dll")] static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int count);
    delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);
    public static IntPtr FindByTitle(string title) {
        IntPtr found = IntPtr.Zero;
        EnumWindows(delegate(IntPtr h, IntPtr l) {
            int len = GetWindowTextLength(h);
            if (len > 0) {
                var sb = new StringBuilder(len + 1);
                GetWindowText(h, sb, sb.Capacity);
                if (sb.ToString() == title) { found = h; return false; }
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    [DllImport("ole32.dll")] public static extern int OleInitialize(IntPtr reserved);
    [DllImport("ole32.dll")] public static extern void OleUninitialize();
    public static string DragToPoint(int x, int y) {
        OleInitialize(IntPtr.Zero);
        int hr = -1;
        int getHrLog = -1;
        var thread = new System.Threading.Thread(delegate() {
            OleInitialize(IntPtr.Zero);
            System.Runtime.InteropServices.ComTypes.IDataObject data = null;
            int getHr = -1;
            for (int attempt = 0; attempt < 10; attempt++) {
                getHr = OleGetClipboard(out data);
                if (getHr == 0) break;
                System.Threading.Thread.Sleep(120);
            }
            int effect;
            hr = getHr == 0 ? DoDragDrop(data, new ProbeSource(), 1, out effect) : getHr;
            getHrLog = getHr;
            OleUninitialize();
        });
        thread.SetApartmentState(System.Threading.ApartmentState.STA);
        Button(LEFTDOWN);
        System.Threading.Thread.Sleep(200);
        thread.Start();
        System.Threading.Thread.Sleep(900);
        SetCursorPos(x, y);
        System.Threading.Thread.Sleep(400);
        for (int i = 0; i < 12; i++) { Move(x + i, y); System.Threading.Thread.Sleep(50); }
        System.Threading.Thread.Sleep(400);
        Button(LEFTUP);
        thread.Join(8000);
        OleUninitialize();
        return "drag-result " + hr + " ole-get-clipboard " + getHrLog;
    }
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int index);
    public static void Button(uint flags) {
        var i = new INPUT { type = 0, U = new INPUTUNION { mi = new MOUSEINPUT { dwFlags = flags } } };
        SendInput(1, new INPUT[] { i }, Marshal.SizeOf(typeof(INPUT)));
    }
}

[ComVisible(true)]
public class FormatEnum : IEnumFORMATETC {
    private readonly FORMATETC[] _items; private int _at = -1;
    public FormatEnum(FORMATETC[] items) { _items = items; }
    public int Next(int count, [MarshalAs(UnmanagedType.LPArray, SizeParamIndex = 0)] FORMATETC[] elems, int[] fetched) {
        int n = 0;
        while (n < count && _at + 1 < _items.Length) { _at++; elems[n] = _items[_at]; n++; }
        if (fetched != null && fetched.Length > 0) fetched[0] = n;
        return n == 0 ? 1 : 0;
    }
    public int Skip(int count) { _at += count; if (_at >= _items.Length) _at = _items.Length - 1; return 0; }
    public int Reset() { _at = -1; return 0; }
    public void Clone(out IEnumFORMATETC clone) { clone = new FormatEnum((FORMATETC[])_items.Clone()); }
}

[ComVisible(true)]
public class ProbeData : IDataObject {
    private readonly int _format; private readonly byte[] _bytes;
    public ProbeData(int format, byte[] bytes) { _format = format; _bytes = bytes; }
    public void GetData(ref FORMATETC format, out STGMEDIUM medium) {
        if (format.cfFormat != _format) throw new COMException("format not available", unchecked((int)0x800401FD));
        IntPtr h = Marshal.AllocHGlobal(_bytes.Length);
        Marshal.Copy(_bytes, 0, h, _bytes.Length);
        medium = new STGMEDIUM();
        medium.tymed = TYMED.TYMED_HGLOBAL;
        medium.unionmember = h;
        medium.pUnkForRelease = null;
    }
    public void GetDataHere(ref FORMATETC format, ref STGMEDIUM medium) { throw new NotSupportedException(); }
    public int QueryGetData(ref FORMATETC format) { return format.cfFormat == _format ? 0 : unchecked((int)0x800401FD); }
    public int GetCanonicalFormatEtc(ref FORMATETC format, out FORMATETC other) { throw new NotSupportedException(); }
    public void SetData(ref FORMATETC format, ref STGMEDIUM medium, bool release) { throw new NotSupportedException(); }
    public IEnumFORMATETC EnumFormatEtc(DATADIR dir) {
        if (dir != DATADIR.DATADIR_GET) throw new COMException("DATADIR_GET only", unchecked((int)0x800401FD));
        return new FormatEnum(new FORMATETC[] { new FORMATETC { cfFormat = (short)_format, ptd = IntPtr.Zero, dwAspect = DVASPECT.DVASPECT_CONTENT, lindex = -1, tymed = TYMED.TYMED_HGLOBAL } });
    }
    public int DAdvise(ref FORMATETC format, ADVF advf, IAdviseSink adviseSink, out int connectionCookie) { throw new NotSupportedException(); }
    public void DUnadvise(int connectionCookie) { throw new NotSupportedException(); }
    public int EnumDAdvise(out IEnumSTATDATA adviseEnum) { throw new NotSupportedException(); }
}

[ComImport, Guid("00000121-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IDropSourceNative {
    [PreserveSig] int QueryContinueDrag([MarshalAs(UnmanagedType.Bool)] bool escapePressed, int keyState);
    [PreserveSig] int GiveFeedback(int effect);
    [PreserveSig] int QueryGetData(ref System.Runtime.InteropServices.ComTypes.FORMATETC format);
    [PreserveSig] int GetData(ref System.Runtime.InteropServices.ComTypes.FORMATETC format, ref System.Runtime.InteropServices.ComTypes.STGMEDIUM medium);
}

[ComImport, Guid("00000122-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IDropTargetNative {
    [PreserveSig] int DragEnter(IntPtr hwnd, [MarshalAs(UnmanagedType.Interface)] object data, int keyState, Native.POINT pt, out int effect);
    [PreserveSig] int DragOver(IntPtr hwnd, [MarshalAs(UnmanagedType.Interface)] object data, int keyState, Native.POINT pt, out int effect);
    [PreserveSig] int Drop(IntPtr hwnd, [MarshalAs(UnmanagedType.Interface)] object data, int keyState, Native.POINT pt, out int effect);
    [PreserveSig] int DragLeave(IntPtr hwnd);
}

[ComVisible(true)]
public class ProbeSource : IDropSourceNative {
    public int QueryContinueDrag(bool escapePressed, int keyState) { return 0; }
    public int GiveFeedback(int effect) { return 0; }
    public int QueryGetData(ref System.Runtime.InteropServices.ComTypes.FORMATETC format) { return 0; }
    public int GetData(ref System.Runtime.InteropServices.ComTypes.FORMATETC format, ref System.Runtime.InteropServices.ComTypes.STGMEDIUM medium) { return unchecked((int)0x80004001); }
}

[ComVisible(true)]
public class ProbeTarget : IDropTargetNative {
    public static readonly List<string> Events = new List<string>();
    public int DragEnter(IntPtr hwnd, object data, int keyState, Native.POINT pt, out int effect) { Events.Add("DragEnter"); effect = 1; return 0; }
    public int DragOver(IntPtr hwnd, object data, int keyState, Native.POINT pt, out int effect) { Events.Add("DragOver"); effect = 1; return 0; }
    public int Drop(IntPtr hwnd, object data, int keyState, Native.POINT pt, out int effect) { Events.Add("Drop"); effect = 1; return 0; }
    public int DragLeave(IntPtr hwnd) { Events.Add("DragLeave"); return 0; }
}
'@

function Write-Log($line) { Write-Output ("PROBE " + $line) }

if ($Mode -eq 'Web') {
  [Native]::SetCursorPos($FromX, $FromY) | Out-Null
  Start-Sleep -Milliseconds 300
  [Native]::Button([Native]::LEFTDOWN)
  Start-Sleep -Milliseconds 300
  $steps = 20
  for ($i = 1; $i -le $steps; $i++) {
    $x = [int]($FromX + ($ToX - $FromX) * $i / $steps)
    $y = [int]($FromY + ($ToY - $FromY) * $i / $steps)
    [Native]::Move($x, $y)
    Start-Sleep -Milliseconds 40
  }
  Start-Sleep -Milliseconds 400
  [Native]::Button([Native]::LEFTUP)
  Start-Sleep -Milliseconds 800
  Write-Log ("web-drag done from " + $FromX + "," + $FromY + " to " + $ToX + "," + $ToY)
  exit 0
}

$hwnd = [Native]::FindByTitle($Title)
if ($hwnd -eq [IntPtr]::Zero) { Write-Log ("window-not-found " + $Title); exit 2 }
$rect = New-Object Native+RECT
[Native]::GetWindowRect($hwnd, [ref]$rect) | Out-Null
Write-Log ("target-window " + $hwnd + " rect " + $rect.Left + "," + $rect.Top + "," + $rect.Right + "," + $rect.Bottom)

Write-Log ([Native]::SetUriListClipboard($UriList))

$cx = [int](($rect.Left + $rect.Right) / 2)
$cy = [int](($rect.Top + $rect.Bottom) / 2)
Write-Log ([Native]::DragToPoint($cx, $cy))