//! `emily install-login-item` / `uninstall-login-item`, and the menu's "Start at Login":
//! a LaunchAgent that starts Emily at login.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use emily_core::legacy;

/// LaunchAgent label and bundle identifier.
pub const LABEL: &str = "dev.emily.agent";
/// The app bundle's executable, relative to the bundle.
const BUNDLE_EXE: &str = "Contents/MacOS/emily";
/// The bundle's name.
pub const BUNDLE_NAME: &str = "Emily.app";
/// The app bundle's executable under the old name, relative to the bundle.
pub const LEGACY_BUNDLE_EXE: &str = "Contents/MacOS/javis";
/// The bundle's name before the assistant was renamed; `emily install` removes it.
pub const LEGACY_BUNDLE_NAME: &str = "Javis.app";

/// Escape text for inclusion in an XML plist.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Render the LaunchAgent plist that runs `exe run` at login.
///
/// `RunAtLoad` is set and `KeepAlive` only restarts Emily after a crash (`SuccessfulExit` is
/// false: a non-zero exit or a signal brings it back). Quitting from the menu, or being asked to
/// quit by `emily install` or by logging out, exits with status 0 and stays quit.
pub fn render_plist(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>run</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
</dict>
</plist>
"#,
        label = LABEL,
        exe = xml_escape(&exe.to_string_lossy()),
    )
}

/// Is `exe` the executable of an app bundle (`.../Something.app/Contents/MacOS/emily`)?
pub fn is_bundled(exe: &Path) -> bool {
    exe.ancestors()
        .any(|a| a.extension().is_some_and(|e| e == "app"))
}

/// The bundle executables an install may have left, in order of preference.
pub fn installed_candidates(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/Applications")];
    dirs.extend(home.map(|h| h.join("Applications")));
    dirs.into_iter()
        .map(|d| d.join(BUNDLE_NAME).join(BUNDLE_EXE))
        .collect()
}

/// The executable the LaunchAgent should start: the app bundle Emily is running from, else an
/// installed bundle, else the running binary.
pub fn choose_exe(current: &Path, installed: Option<PathBuf>) -> PathBuf {
    if is_bundled(current) {
        return current.to_path_buf();
    }
    installed.unwrap_or_else(|| current.to_path_buf())
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn plist_path() -> Result<PathBuf> {
    Ok(home()
        .context("HOME is not set")?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

/// Is Emily set to start at login?
pub fn is_enabled() -> bool {
    plist_path().is_ok_and(|p| p.exists())
}

fn user_id() -> Result<String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .context("could not run `id -u`")?;
    if !out.status.success() {
        bail!("`id -u` failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("launchctl")
        .args(args)
        .output()
        .context("could not run launchctl")
}

/// The executable to register when nothing says otherwise.
fn default_exe() -> Result<PathBuf> {
    let current = std::env::current_exe().context("could not determine the current executable")?;
    let home = home();
    let installed = installed_candidates(home.as_deref())
        .into_iter()
        .find(|p| p.exists());
    Ok(choose_exe(&current, installed))
}

fn write_plist(exe: &Path) -> Result<PathBuf> {
    let plist = plist_path()?;
    if let Some(parent) = plist.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    std::fs::write(&plist, render_plist(exe))
        .with_context(|| format!("could not write {}", plist.display()))?;
    Ok(plist)
}

/// Turn "Start at Login" on or off from the menu. Only the LaunchAgent file changes: it takes
/// effect at the next login, and a copy of Emily that is already running is left alone (loading
/// the agent now would start a second one, and unloading it could end this one).
pub fn set_enabled(enabled: bool) -> Result<()> {
    if enabled {
        write_plist(&default_exe()?)?;
        return Ok(());
    }
    let plist = plist_path()?;
    match std::fs::remove_file(&plist) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not remove {}", plist.display())),
    }
}

/// Register `exe` as the login item and (re)load it now, which also starts it.
pub fn install_for(exe: &Path) -> Result<()> {
    let plist = write_plist(exe)?;
    let domain = format!("gui/{}", user_id()?);
    let plist_str = plist.to_string_lossy().into_owned();
    // Reload cleanly if an older copy is loaded; failure just means it was not loaded.
    let _ = launchctl(&["bootout", &domain, &plist_str]);
    let mut out = launchctl(&["bootstrap", &domain, &plist_str])?;
    if !out.status.success() {
        // `bootout` returns before the old job is gone; a bootstrap right after it can fail.
        std::thread::sleep(std::time::Duration::from_secs(2));
        out = launchctl(&["bootstrap", &domain, &plist_str])?;
    }
    if !out.status.success() {
        bail!(
            "launchctl bootstrap failed: {}\nThe plist was written to {}; it will load at your next login.",
            String::from_utf8_lossy(&out.stderr).trim(),
            plist.display()
        );
    }
    // Loading normally starts it (RunAtLoad), but not always right after a reinstall: the old
    // copy can still be exiting, and its clean exit is not restarted. Start it if it is not
    // running (no `-k`: a running copy is left alone).
    let _ = launchctl(&["kickstart", &format!("{domain}/{LABEL}")]);
    Ok(())
}

/// The plist of the LaunchAgent the assistant had under its old name.
pub fn legacy_plist_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", legacy::OLD_LAUNCH_AGENT_LABEL))
}

/// Unload and delete the LaunchAgent of the old name (`dev.javis.agent`), which would otherwise
/// keep starting the old app at login next to the new one. Returns whether there was one.
pub fn remove_legacy(home: &Path) -> bool {
    let plist = legacy_plist_path(home);
    let mut found = false;
    if let Ok(uid) = user_id() {
        // By label, so it also works when the plist is already gone; failing only means that it
        // was not loaded.
        let target = format!("gui/{uid}/{}", legacy::OLD_LAUNCH_AGENT_LABEL);
        found = launchctl(&["bootout", &target]).is_ok_and(|o| o.status.success());
    }
    match std::fs::remove_file(&plist) {
        Ok(()) => found = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!(
            "Could not remove the old login item {} ({e}); delete it yourself.",
            plist.display()
        ),
    }
    found
}

/// Write the LaunchAgent and load it (`emily install-login-item`).
pub fn install() -> Result<()> {
    let exe = default_exe()?;
    install_for(&exe)?;
    if let Some(home) = home()
        && remove_legacy(&home)
    {
        println!("Removed the old login item.");
    }
    println!("Emily will now start at login: {}", exe.display());
    println!("LaunchAgent: {}", plist_path()?.display());
    Ok(())
}

/// Unload and delete the LaunchAgent.
pub fn uninstall() -> Result<()> {
    let plist = plist_path()?;
    if !plist.exists() {
        println!(
            "No login item installed ({} does not exist).",
            plist.display()
        );
        return Ok(());
    }
    let domain = format!("gui/{}", user_id()?);
    let _ = launchctl(&["bootout", &domain, &plist.to_string_lossy()]);
    std::fs::remove_file(&plist)
        .with_context(|| format!("could not remove {}", plist.display()))?;
    println!("Removed the login item.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_login_item_is_found_in_the_users_launch_agents() {
        assert_eq!(
            legacy_plist_path(Path::new("/Users/me")),
            PathBuf::from("/Users/me/Library/LaunchAgents/dev.javis.agent.plist")
        );
    }

    #[test]
    fn plist_has_required_keys() {
        let text = render_plist(Path::new("/Applications/Emily.app/Contents/MacOS/emily"));
        assert!(text.contains("<string>dev.emily.agent</string>"));
        assert!(text.contains("<string>/Applications/Emily.app/Contents/MacOS/emily</string>"));
        assert!(text.contains("<string>run</string>"));
        assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"));
        // Restart after a crash only: a clean exit (Quit) stays quit.
        assert!(text.contains(
            "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>"
        ));
        assert!(text.starts_with("<?xml"));
        assert!(text.trim_end().ends_with("</plist>"));
    }

    #[test]
    fn the_plist_is_well_formed_enough_to_parse() {
        let text = render_plist(Path::new("/Applications/Emily.app/Contents/MacOS/emily"));
        // Every tag that opens is closed, in order (the plist has no attributes but the root).
        let mut stack: Vec<&str> = Vec::new();
        for tag in text.split('<').skip(1).filter_map(|t| t.split('>').next()) {
            if tag.starts_with('?') || tag.starts_with('!') || tag.ends_with('/') {
                continue;
            }
            match tag.strip_prefix('/') {
                Some(name) => assert_eq!(stack.pop(), Some(name), "{text}"),
                None => stack.push(tag.split_whitespace().next().unwrap_or(tag)),
            }
        }
        assert!(stack.is_empty(), "{stack:?}");
    }

    #[test]
    fn plist_escapes_paths() {
        let text = render_plist(Path::new("/Users/a&b/<x>/emily"));
        assert!(text.contains("/Users/a&amp;b/&lt;x&gt;/emily"));
        assert!(!text.contains("a&b"));
    }

    #[test]
    fn bundles_are_recognised_by_path() {
        assert!(is_bundled(Path::new(
            "/Applications/Emily.app/Contents/MacOS/emily"
        )));
        assert!(is_bundled(Path::new(
            "/Users/me/Applications/Emily.app/Contents/MacOS/emily"
        )));
        assert!(!is_bundled(Path::new("/usr/local/bin/emily")));
        assert!(!is_bundled(Path::new("/Users/me/my.application/bin/emily")));
    }

    #[test]
    fn the_running_bundle_wins_then_an_installed_one() {
        let bundled = Path::new("/Users/me/Applications/Emily.app/Contents/MacOS/emily");
        let loose = Path::new("/usr/local/bin/emily");
        let installed = PathBuf::from("/Applications/Emily.app/Contents/MacOS/emily");
        assert_eq!(choose_exe(bundled, Some(installed.clone())), bundled);
        assert_eq!(choose_exe(loose, Some(installed.clone())), installed);
        assert_eq!(choose_exe(loose, None), loose);
    }

    #[test]
    fn installed_bundles_are_looked_for_system_wide_then_per_user() {
        let found = installed_candidates(Some(Path::new("/Users/me")));
        assert_eq!(
            found,
            vec![
                PathBuf::from("/Applications/Emily.app/Contents/MacOS/emily"),
                PathBuf::from("/Users/me/Applications/Emily.app/Contents/MacOS/emily"),
            ]
        );
        assert_eq!(installed_candidates(None).len(), 1);
    }
}
