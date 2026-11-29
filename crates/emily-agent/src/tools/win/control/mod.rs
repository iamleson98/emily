//! Music, volume, apps, appearance, clipboard, what is on screen, links and screen power: the
//! Windows versions of the Mac tools in `tools/mac/control`, with the same names, arguments and
//! answers.
//!
//! Every tool runs a constant PowerShell script through [`crate::tools::win::ps`]; names,
//! queries and levels reach the script only as `EMILY_*` environment variables, never as script
//! text. Small C# helpers for Win32 and COM calls are compiled by the script with `Add-Type`
//! (Windows PowerShell 5.1: C# 5 only). Programs are started directly, without a shell.
//!
//! Apple-only tools (`shortcuts_list`, `shortcuts_run`, iMessage/SMS) are not offered.

use std::sync::Arc;

use serde_json::Value;

use crate::error::AgentError;
use crate::tools::Tool;

/// The C# helper shared by the scripts that need windows: listing, closing and focusing
/// top-level windows, the foreground window, window bounds, and two broadcast messages.
/// C# 5 only (Windows PowerShell compiles with the .NET Framework 4 compiler).
macro_rules! win_cs {
    () => {
        r##"using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

[StructLayout(LayoutKind.Sequential)]
public struct EmilyRect
{
    public int Left;
    public int Top;
    public int Right;
    public int Bottom;
}

public static class EmilyWin
{
    public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc proc, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")] static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr h, uint cmd);
    [DllImport("user32.dll")] static extern int GetWindowLong(IntPtr h, int index);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll")] static extern int GetWindowTextLength(IntPtr h);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out EmilyRect r);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", CharSet = CharSet.Unicode)]
    static extern IntPtr SendMessageTimeoutStr(IntPtr h, uint msg, IntPtr w, string l, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW")]
    static extern IntPtr SendMessageTimeoutPtr(IntPtr h, uint msg, IntPtr w, IntPtr l, uint flags, uint timeout, out IntPtr result);
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    [DllImport("dwmapi.dll", EntryPoint = "DwmGetWindowAttribute")]
    static extern int DwmGetInt(IntPtr h, int attr, out int value, int size);
    [DllImport("dwmapi.dll", EntryPoint = "DwmGetWindowAttribute")]
    static extern int DwmGetRect(IntPtr h, int attr, out EmilyRect value, int size);

    // Real pixels on high-DPI screens (call before measuring or capturing anything).
    public static void Init() { SetProcessDPIAware(); }

    static string Title(IntPtr h)
    {
        int n = GetWindowTextLength(h);
        if (n <= 0) { return ""; }
        StringBuilder sb = new StringBuilder(n + 1);
        GetWindowText(h, sb, sb.Capacity);
        return sb.ToString().Replace('\t', ' ').Replace('\r', ' ').Replace('\n', ' ');
    }

    static string Describe(IntPtr h)
    {
        uint pid;
        GetWindowThreadProcessId(h, out pid);
        return h.ToInt64().ToString() + "\t" + pid.ToString() + "\t" + Title(h);
    }

    // A window the user sees in Alt-Tab: visible, titled, not a tool window or owned popup, not cloaked.
    static bool InSwitcher(IntPtr h)
    {
        if (!IsWindowVisible(h)) { return false; }
        if (GetWindowTextLength(h) == 0) { return false; }
        int ex = GetWindowLong(h, -20);
        if ((ex & 0x80) != 0) { return false; }
        if (GetWindow(h, 4) != IntPtr.Zero && (ex & 0x40000) == 0) { return false; }
        int cloaked;
        if (DwmGetInt(h, 14, out cloaked, 4) == 0 && cloaked != 0) { return false; }
        return true;
    }

    // One line per window: handle, process id, title (tab-separated).
    public static string[] ListWindows()
    {
        List<string> list = new List<string>();
        EnumProc cb = delegate(IntPtr h, IntPtr l)
        {
            if (InSwitcher(h)) { list.Add(Describe(h)); }
            return true;
        };
        EnumWindows(cb, IntPtr.Zero);
        GC.KeepAlive(cb);
        return list.ToArray();
    }

    // The window in front: handle, process id, title; empty when there is none.
    public static string Foreground()
    {
        IntPtr h = GetForegroundWindow();
        if (h == IntPtr.Zero) { return ""; }
        return Describe(h);
    }

    // Ask a window to close (like its close button); it may still ask about unsaved work.
    public static bool Close(long hwnd)
    {
        IntPtr h = new IntPtr(hwnd);
        if (!IsWindow(h)) { return false; }
        return PostMessage(h, 0x10, IntPtr.Zero, IntPtr.Zero);
    }

    public static bool Exists(long hwnd) { return IsWindow(new IntPtr(hwnd)); }

    public static bool Focus(long hwnd)
    {
        IntPtr h = new IntPtr(hwnd);
        if (!IsWindow(h)) { return false; }
        if (IsIconic(h)) { ShowWindow(h, 9); }
        IntPtr fg = GetForegroundWindow();
        uint ignore;
        uint fgThread = 0;
        if (fg != IntPtr.Zero) { fgThread = GetWindowThreadProcessId(fg, out ignore); }
        uint me = GetCurrentThreadId();
        bool attached = false;
        if (fgThread != 0 && fgThread != me) { attached = AttachThreadInput(me, fgThread, true); }
        BringWindowToTop(h);
        bool ok = SetForegroundWindow(h);
        if (attached) { AttachThreadInput(me, fgThread, false); }
        return ok;
    }

    // "left,top,right,bottom" in screen pixels, without the invisible resize border.
    public static string Bounds(long hwnd)
    {
        IntPtr h = new IntPtr(hwnd);
        EmilyRect r;
        if (DwmGetRect(h, 9, out r, Marshal.SizeOf(typeof(EmilyRect))) != 0)
        {
            if (!GetWindowRect(h, out r)) { return ""; }
        }
        return r.Left.ToString() + "," + r.Top.ToString() + "," + r.Right.ToString() + "," + r.Bottom.ToString();
    }

    // Tell every window that a system setting changed (for example "ImmersiveColorSet").
    public static void SettingChanged(string area)
    {
        IntPtr result;
        SendMessageTimeoutStr(new IntPtr(0xffff), 0x1A, IntPtr.Zero, area, 2, 5000, out result);
    }

    // WM_SYSCOMMAND / SC_MONITORPOWER / 2: turn the displays off.
    public static void MonitorOff()
    {
        IntPtr result;
        SendMessageTimeoutPtr(new IntPtr(0xffff), 0x112, new IntPtr(0xF170), new IntPtr(2), 2, 2000, out result);
    }
}"##
    };
}

/// PowerShell that compiles the C# helper above; put it first in a script that needs it.
macro_rules! win_helper {
    () => {
        concat!(
            "$emilyCs = @'\n",
            win_cs!(),
            "\n'@\nAdd-Type -TypeDefinition $emilyCs\n[EmilyWin]::Init()\n"
        )
    };
}

/// PowerShell: `Await $operation ([ResultType])` waits for a Windows Runtime async operation.
macro_rules! ps_await {
    () => {
        r##"Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTask = @([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
function Await($op, [Type]$type) {
  $task = $asTask.MakeGenericMethod($type).Invoke($null, @($op))
  if (-not $task.Wait(15000)) { throw 'Windows did not answer in time' }
  $task.Result
}
"##
    };
}

/// PowerShell: `Get-AppInfo $processId $title` gives `@{proc; name}`: the process name and the
/// name the user knows ("Google Chrome"; the window title for packaged apps hosted by
/// `ApplicationFrameHost`).
macro_rules! ps_app_info {
    () => {
        r##"$script:appCache = @{}
function Get-AppInfo([int]$procId, [string]$title) {
  if (-not $script:appCache.ContainsKey($procId)) {
    $pname = ''
    $desc = ''
    try {
      $p = Get-Process -Id $procId
      $pname = [string]$p.ProcessName
      try { $desc = ([string]$p.MainModule.FileVersionInfo.FileDescription).Trim() } catch {}
    } catch {}
    $script:appCache[$procId] = @($pname, $desc)
  }
  $pname = $script:appCache[$procId][0]
  $desc = $script:appCache[$procId][1]
  if ($pname -eq 'ApplicationFrameHost' -and $title) { $name = $title }
  elseif ($desc) { $name = $desc }
  else { $name = $pname }
  if ($name.Length -gt 60) { $name = $name.Substring(0, 60) }
  @{ proc = $pname; name = $name }
}
"##
    };
}

pub mod appearance;
pub mod apps;
pub mod clipboard;
pub mod media;
pub mod screen;
pub mod screen_read;
pub mod system;
pub mod volume;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(media::Media),
        Arc::new(volume::Volume),
        Arc::new(apps::Apps),
        Arc::new(appearance::Appearance),
        Arc::new(clipboard::ClipboardRead),
        Arc::new(clipboard::ClipboardWrite),
        Arc::new(screen::ScreenContext),
        Arc::new(screen_read::ScreenRead),
        Arc::new(system::OpenUrl),
        Arc::new(system::ScreenPower),
    ]
}

/// The lower-cased enum field `key` of `input`, checked against `allowed`.
pub(crate) fn enum_field(input: &Value, key: &str, allowed: &[&str]) -> Result<String, AgentError> {
    let value = input
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AgentError::tool(format!("missing required argument `{key}`")))?;
    if allowed.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(AgentError::tool(format!(
            "unknown {key} `{value}`; use one of: {}",
            allowed.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enum_field_validates() {
        let v = json!({"action": " Play "});
        assert_eq!(
            enum_field(&v, "action", &["play", "pause"]).unwrap(),
            "play"
        );
        assert!(enum_field(&json!({"action": "x"}), "action", &["play"]).is_err());
        assert!(enum_field(&json!({}), "action", &["play"]).is_err());
    }

    #[test]
    fn all_tools_have_valid_unique_names() {
        let tools = tools();
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(names.len(), 10);
        for n in &names {
            assert!(crate::tools::is_valid_tool_name(n), "{n}");
        }
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len());
        // Apple-only tools are not offered on Windows.
        assert!(!names.iter().any(|n| n.starts_with("shortcuts")));
    }

    /// Every constant script must be valid PowerShell (the Windows counterpart of the Mac's
    /// `osacompile` test). Nothing is run.
    #[cfg(windows)]
    #[tokio::test]
    async fn embedded_scripts_parse() {
        let scripts: Vec<(&'static str, &'static str)> = vec![
            ("media", media::SCRIPT),
            ("media_search", media::SEARCH_SCRIPT),
            ("volume", volume::SCRIPT),
            ("apps_list", apps::LIST_SCRIPT),
            ("apps_installed", apps::INSTALLED_SCRIPT),
            ("apps_open", apps::OPEN_SCRIPT),
            ("apps_quit", apps::QUIT_SCRIPT),
            ("apps_focus", apps::FOCUS_SCRIPT),
            ("appearance", appearance::SCRIPT),
            ("clipboard_read", clipboard::READ_SCRIPT),
            ("clipboard_write", clipboard::WRITE_SCRIPT),
            ("screen", screen::SCRIPT),
            ("screen_read", screen_read::SCRIPT),
            ("open_url", system::OPEN_SCRIPT),
            ("display_sleep", system::DISPLAY_SLEEP_SCRIPT),
        ];
        for (name, script) in scripts {
            let errors = crate::tools::win::ps::parse_errors(script).await;
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
    }
}
