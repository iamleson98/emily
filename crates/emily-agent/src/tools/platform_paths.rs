//! Path helpers shared by the file tools ([`super::files`], [`super::file_ops`]).
//!
//! macOS behaviour is the baseline and stays as it was: every Windows rule below is switched by
//! a `windows` flag that is `false` there. The rules take the flag as a parameter (the callers
//! pass `cfg!(windows)`), so the Windows rules are unit-tested on every platform.
//!
//! Windows rules, in short:
//! - the home folder is `USERPROFILE`, and `canonicalize` hides the `\\?\` prefix (`dunce`);
//! - paths compare case-insensitively (NTFS), so `~/APPDATA/x` is the same place as `~\AppData\x`;
//! - `~\AppData` (Roaming, Local, LocalLow) is protected, as `~/Library` is on macOS;
//! - a user-given path may not use alternate data streams (`a.txt:stream`), device names (`CON`,
//!   `nul.txt`), names ending in a dot or space, network/verbatim/device prefixes (`\\server\x`,
//!   `\\?\`, `\\.\`), drive-relative paths (`C:foo`), or characters Windows does not allow.
//!
//! Symlinks and NTFS junctions: all escape checks canonicalize first, and canonicalizing follows
//! both (it asks Windows for the final path). A final link that is *not* followed (move or delete
//! the link itself) is detected with [`is_link_like`], which also sees junctions.

use std::borrow::Cow;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};

/// Whether this build runs on Windows.
pub(crate) const WINDOWS: bool = cfg!(windows);

/// The user's home folder: `USERPROFILE` on Windows, `HOME` elsewhere. `None` when unset or empty.
pub(crate) fn home_dir() -> Option<PathBuf> {
    let var = if WINDOWS { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `std::fs::canonicalize`; on Windows without the `\\?\` prefix (a verbatim path would never
/// compare equal to the home folder).
pub(crate) fn canonicalize(p: &Path) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    {
        dunce::canonicalize(p)
    }
    #[cfg(not(windows))]
    {
        p.canonicalize()
    }
}

/// What the user's recycling place is called, for messages.
pub(crate) fn trash_name() -> &'static str {
    if WINDOWS { "Recycle Bin" } else { "Trash" }
}

/// What the bin's own command to undo a delete is called, for messages.
pub(crate) fn put_back_name() -> &'static str {
    if WINDOWS { "Restore" } else { "Put Back" }
}

/// What the user's file browser is called, for messages.
pub(crate) fn file_manager_name() -> &'static str {
    if WINDOWS { "File Explorer" } else { "Finder" }
}

/// A path as shown to the user: `/` between the parts on every platform.
pub(crate) fn display(p: &Path) -> String {
    let s = p.to_string_lossy();
    if WINDOWS {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

/// Whether metadata describes a link that points elsewhere: a symlink, or on Windows also a
/// junction or any other reparse point. (`FileType::is_symlink` may not report junctions.)
pub(crate) fn is_link_like(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        /// `FILE_ATTRIBUTE_REPARSE_POINT`.
        const REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// `path.starts_with(base)`, component-wise; with `ci` ignoring letter case.
pub(crate) fn starts_with_rules(path: &Path, base: &Path, ci: bool) -> bool {
    strip_prefix_rules(path, base, ci).is_some()
}

/// `path.strip_prefix(base)` as an option; with `ci` ignoring letter case.
pub(crate) fn strip_prefix_rules(path: &Path, base: &Path, ci: bool) -> Option<PathBuf> {
    if !ci {
        return path.strip_prefix(base).ok().map(Path::to_path_buf);
    }
    let low = |c: Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
    let mut comps = path.components();
    for b in base.components() {
        if low(comps.next()?) != low(b) {
            return None;
        }
    }
    Some(comps.as_path().to_path_buf())
}

/// [`starts_with_rules`] with this platform's case rule.
pub(crate) fn path_starts_with(path: &Path, base: &Path) -> bool {
    starts_with_rules(path, base, WINDOWS)
}

/// [`strip_prefix_rules`] with this platform's case rule.
pub(crate) fn strip_base(path: &Path, base: &Path) -> Option<PathBuf> {
    strip_prefix_rules(path, base, WINDOWS)
}

/// Whether `path` has a `.git` component (any case: the common file systems ignore it): git's
/// own data, which runs code (hooks, config) outside any sandbox when git next runs.
pub(crate) fn has_git_component(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
}

/// The error for a change to git's own data.
pub(crate) const GIT_DATA_REFUSED: &str =
    "git's own data (a .git folder) is never changed by these tools: use git itself";

/// Whether the home-relative `rel` is a protected place: `~/Library` and `~/Applications` on
/// macOS, `~\AppData` (and its old junction names) on Windows, and on both any component
/// starting with `.` (`~/.ssh`, Emily's own config).
pub(crate) fn protected_by_name(rel: &Path, windows: bool) -> bool {
    let first_is_protected = rel.components().next().is_some_and(|first| {
        let first = first.as_os_str().to_string_lossy().to_lowercase();
        if windows {
            matches!(
                first.as_str(),
                "appdata" | "application data" | "local settings"
            )
        } else {
            first == "library" || first == "applications"
        }
    });
    first_is_protected
        || rel
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

/// Whether `input` names a place relative to the workspace: no `~`, not absolute (on Windows
/// also not rooted with `\` and not on a drive).
pub(crate) fn is_workspace_relative_rules(input: &str, windows: bool) -> bool {
    let p = input.trim();
    if p.starts_with('~') || p.starts_with('/') {
        return false;
    }
    if windows {
        let b = p.as_bytes();
        if p.starts_with('\\') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') {
            return false;
        }
    }
    true
}

/// [`is_workspace_relative_rules`] for this platform.
pub(crate) fn is_workspace_relative(input: &str) -> bool {
    is_workspace_relative_rules(input, WINDOWS)
}

/// On Windows `\` and `/` both separate; make it `/` so `~\x` is handled like `~/x`.
pub(crate) fn normalize_separators(s: &str, windows: bool) -> Cow<'_, str> {
    if windows && s.contains('\\') {
        Cow::Owned(s.replace('\\', "/"))
    } else {
        Cow::Borrowed(s)
    }
}

/// Names Windows treats as devices, in any folder and with any extension.
fn is_reserved_device_name(component: &str) -> bool {
    // `CON.txt` and `con .txt` are the device too: only the part before the first dot counts.
    let stem = component
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        s => {
            // COM1-COM9 and LPT1-LPT9, also with the superscript digits Windows accepts.
            let digits = s.strip_prefix("COM").or_else(|| s.strip_prefix("LPT"));
            digits.is_some_and(|d| {
                let mut chars = d.chars();
                matches!(
                    (chars.next(), chars.next()),
                    (Some('1'..='9' | '¹' | '²' | '³'), None)
                )
            })
        }
    }
}

/// Refuse Windows path tricks in text the user (or model) gave. Does nothing when `windows` is
/// false. Run it on the raw input, before `~` and separators are handled.
pub(crate) fn check_user_path_text(s: &str, windows: bool) -> Result<(), &'static str> {
    if !windows {
        return Ok(());
    }
    // `\\server\share`, `\\?\C:\x`, `\\.\NUL` (also with forward slashes).
    let mut chars = s.chars();
    if matches!(chars.next(), Some('\\' | '/')) && matches!(chars.next(), Some('\\' | '/')) {
        return Err("network, device and `\\\\?\\` paths are not allowed");
    }
    // A drive letter is only fine as `C:\` or `C:/`; `C:foo` depends on the current folder there.
    let b = s.as_bytes();
    let rest = if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        if b.len() < 3 || !matches!(b[2], b'/' | b'\\') {
            return Err("drive-relative paths such as C:foo are not allowed");
        }
        &s[2..]
    } else {
        s
    };
    // Any other `:` is an alternate data stream (`a.txt:stream`) or a device path.
    if rest.contains(':') {
        return Err("`:` is not allowed in paths (alternate data streams)");
    }
    if rest
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*') || c.is_control())
    {
        return Err("that path has characters Windows does not allow");
    }
    for comp in rest.split(['/', '\\']) {
        if comp.is_empty() || comp == "." || comp == ".." {
            continue;
        }
        if comp.ends_with('.') || comp.ends_with(' ') {
            return Err("names ending in a dot or a space are not allowed");
        }
        if is_reserved_device_name(comp) {
            return Err("that name is reserved by Windows (a device name)");
        }
    }
    Ok(())
}

/// Windows way to start a program with one path argument.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WinArg {
    /// A normal argument (Rust quotes it).
    Plain(std::ffi::OsString),
    /// Used as is: `explorer /select,"path"` needs its own quoting.
    Raw(std::ffi::OsString),
}

/// What to run to show `path` the way `mode` says, without any shell: `notepad.exe` for text
/// (so a script is shown, never run), `explorer /select,` to reveal, `explorer.exe` to open a
/// document or folder. The path is one argument; it has passed the path checks, so it holds no
/// quote character (Windows does not allow `"` in names).
#[cfg(any(windows, test))]
pub(crate) fn windows_open_command(
    mode: super::files::OpenMode,
    path: &Path,
) -> (&'static str, WinArg) {
    use super::files::OpenMode;
    match mode {
        // Quoted as one raw argument: explorer splits an unquoted argument at commas
        // (`a,b.pdf`), and a path cannot contain `"` on Windows.
        OpenMode::Open => {
            let mut arg = std::ffi::OsString::from("\"");
            arg.push(path.as_os_str());
            arg.push("\"");
            ("explorer.exe", WinArg::Raw(arg))
        }
        OpenMode::Text => ("notepad.exe", WinArg::Plain(path.as_os_str().to_owned())),
        OpenMode::Reveal => {
            let mut arg = std::ffi::OsString::from("/select,\"");
            arg.push(path.as_os_str());
            arg.push("\"");
            ("explorer.exe", WinArg::Raw(arg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bad(s: &str) {
        assert!(
            check_user_path_text(s, true).is_err(),
            "should refuse {s:?}"
        );
    }

    fn good(s: &str) {
        assert!(check_user_path_text(s, true).is_ok(), "should allow {s:?}");
    }

    #[test]
    fn nothing_changes_off_windows() {
        for s in [
            "a.txt:stream",
            "CON",
            "nul.txt",
            "\\\\server\\x",
            "C:foo",
            "x.",
        ] {
            assert!(check_user_path_text(s, false).is_ok(), "{s}");
        }
        assert!(is_workspace_relative_rules("C:foo", false));
        assert!(is_workspace_relative_rules("\\x", false));
        assert!(!is_workspace_relative_rules("/x", false));
        assert!(!is_workspace_relative_rules("~/x", false));
        assert_eq!(normalize_separators("a\\b", false), "a\\b");
        let rel = Path::new("appdata/x");
        assert!(!protected_by_name(rel, false));
        assert!(protected_by_name(Path::new("Library/x"), false));
        assert!(protected_by_name(Path::new("Applications"), false));
    }

    #[test]
    fn windows_refuses_path_tricks() {
        for s in [
            "a.txt:stream",
            "~/a.txt:stream",
            "C:\\Users\\x\\a.txt:hidden",
            "dir:x/a.txt",
            "CON",
            "con",
            "~/Desktop/nul.txt",
            "dir\\AUX\\a.txt",
            "Com1",
            "lpt9.log",
            "COM0x",
            "x.",
            "dir./a.txt",
            "name ",
            "\\\\server\\share\\x",
            "//server/share/x",
            "\\\\?\\C:\\x",
            "\\\\.\\NUL",
            "C:foo",
            "C:",
            "d:x\\y",
            "a<b",
            "a|b",
            "a*.txt",
            "a?.txt",
            "a\u{1}b",
        ] {
            if s == "COM0x" {
                good(s); // not a device name
            } else {
                bad(s);
            }
        }
    }

    #[test]
    fn windows_allows_ordinary_paths() {
        for s in [
            "notes/todo.md",
            "~/Desktop/a.txt",
            "~\\Desktop\\a.txt",
            "C:\\Users\\me\\Desktop\\a.txt",
            "c:/Users/me/a.txt",
            "..",
            "./a/./b.txt",
            "console.txt",
            "com10",
            "a.b.c",
            ".hidden",
            "CONTROL/x",
        ] {
            good(s);
        }
    }

    #[test]
    fn separators_and_roots() {
        assert_eq!(normalize_separators("~\\a\\b", true), "~/a/b");
        assert_eq!(normalize_separators("~/a", true), "~/a");
        for rooted in ["\\x", "/x", "C:\\x", "c:/x", "~\\x", "~/x", "~"] {
            assert!(!is_workspace_relative_rules(rooted, true), "{rooted}");
        }
        for rel in ["x", "a\\b", "a/b.txt", ".", ""] {
            assert!(is_workspace_relative_rules(rel, true), "{rel}");
        }
    }

    #[test]
    fn windows_protects_appdata_in_any_case() {
        for p in [
            "AppData",
            "appdata/Roaming/x",
            "APPDATA/Local",
            "AppData/LocalLow",
            "Application Data",
            ".ssh/id",
            "Desktop/.hidden",
        ] {
            assert!(protected_by_name(Path::new(p), true), "{p}");
        }
        for p in ["Desktop/appdata", "Documents/x", "Library/x"] {
            assert!(!protected_by_name(Path::new(p), true), "{p}");
        }
    }

    #[test]
    fn case_insensitive_prefix_only_when_asked() {
        let home = Path::new("/h/Users/Me");
        let p = Path::new("/H/USERS/me/AppData/x");
        assert!(!starts_with_rules(p, home, false));
        assert!(starts_with_rules(p, home, true));
        assert_eq!(
            strip_prefix_rules(p, home, true),
            Some(PathBuf::from("AppData/x"))
        );
        assert_eq!(strip_prefix_rules(Path::new("/h/Users"), home, true), None);
        assert_eq!(strip_prefix_rules(home, home, true), Some(PathBuf::new()));
        assert_eq!(
            strip_prefix_rules(Path::new("/h/Users/Me/a"), home, false),
            Some(PathBuf::from("a"))
        );
    }

    #[test]
    fn windows_open_commands_never_use_a_shell() {
        use super::super::files::OpenMode;
        let p = Path::new("C:\\Users\\me\\My Docs\\a.pdf");
        let (prog, arg) = windows_open_command(OpenMode::Open, p);
        assert_eq!(prog, "explorer.exe");
        assert_eq!(arg, WinArg::Raw("\"C:\\Users\\me\\My Docs\\a.pdf\"".into()));
        let (prog, _) = windows_open_command(OpenMode::Text, p);
        assert_eq!(prog, "notepad.exe");
        let (prog, arg) = windows_open_command(OpenMode::Reveal, p);
        assert_eq!(prog, "explorer.exe");
        assert_eq!(
            arg,
            WinArg::Raw("/select,\"C:\\Users\\me\\My Docs\\a.pdf\"".into())
        );
    }
}
