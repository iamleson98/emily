# App shell reference: tao + tray-icon + global-hotkey + keyring + directories + clap + packaging

Verified 2026-11-26 on Rust 1.100.0, macOS (Apple Silicon). Every Rust snippet below was compiled with `cargo check` in the scratch crate `research-shell`. The paths printed in section 3 come from a real `cargo run --bin paths_probe`. Nothing here ran the GUI or touched the Keychain.

## 0. Cargo.toml (exact, verified)

```toml
[package]
name = "voice-agent"
version = "0.1.0"
edition = "2024"

[dependencies]
tao = "0.38.0"
tray-icon = "0.27.0"            # default feature "libappindicator" is Linux-only; no features needed on macOS
global-hotkey = "0.10.0"
keyring = "4.2.0"               # default feature "v1" pulls apple-native-keyring-store/keychain on macOS
directories = "6.0.0"
clap = { version = "4.6.10", features = ["derive"] }
tokio = { version = "1.54.1", features = ["rt-multi-thread", "macros", "time", "sync"] }
crossbeam-channel = "0.5.17"    # only if you use the receiver() channels directly
```

Resolved transitive: `muda 0.22.0` (menus, re-exported as `tray_icon::menu`).

Feature notes:
- `tao`: no features needed for macOS. The macOS-only traits live in `tao::platform::macos`.
- `tray-icon`: none needed on macOS. `muda-*` / `ksni` features are Linux or optional.
- `global-hotkey`: `serde` and `tracing` are optional; not needed.
- `keyring` v4 (NOT v3): features are `v1` (default, the classic `Entry` API, enables Keychain on macOS) and `cli` (demo/CLI stack, do not use). Keep defaults. `default-features = false` would break it with no store. Entry API and `keyring::Error` come from `keyring-core` 1.1.0. Store backend is `apple-native-keyring-store` 1.0.3. Optional `protected` feature enables the Data Protection keychain (`security-framework/OSX_10_15`), which is not needed for a plain login-keychain item.
- `clap` v4: latest 4.6.10. The `derive` feature is required for `#[derive(Parser)]`.

## 1. Event loop, tray, hotkey, menu, cross-thread wake (verified)

Source: `/private/tmp/claude-501/-Users-leminh-Library-Application-Support-Claude-scratch-workspaces-fb546c0c-144f-48a7-a1ab-380a89e8a01f-a05515be-7971-4ff1-8d39-cac9492a20fe-scratch-2026-11-26-2c0bb1/1441d9cb-4b32-4bc2-b510-05ce78d87895/scratchpad/research-shell/src/main.rs`

```rust
use std::time::Duration;

use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::macos::{ActivationPolicy, EventLoopExtMacOS},
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem},
};

#[derive(Debug)]
enum UserEvent {
    Status(String),
    Hotkey(GlobalHotKeyEvent),
    Menu(MenuEvent),
}

fn main() {
    // EventLoop must be created and run on the main thread.
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    // macOS-only; must be called before run(). Hides the Dock icon.
    event_loop.set_activation_policy(ActivationPolicy::Accessory);

    // Proxy is Send + Clone: use it to wake the loop from any thread.
    let proxy = event_loop.create_proxy();

    // Forward crossbeam-channel events into the tao loop as user events.
    {
        let p = proxy.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |e| {
            let _ = p.send_event(UserEvent::Hotkey(e));
        }));
    }
    {
        let p = proxy.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e| {
            let _ = p.send_event(UserEvent::Menu(e));
        })));
    }

    // Background tokio runtime pushes status updates through the proxy.
    {
        let p = proxy.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                let mut n = 0u32;
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    n += 1;
                    if p.send_event(UserEvent::Status(format!("Listening ({n})"))).is_err() {
                        break; // event loop gone
                    }
                }
            });
        });
    }

    // Hotkey manager: create on main thread, keep alive for the process lifetime.
    let hotkeys = GlobalHotKeyManager::new().expect("hotkey manager");
    let ptt = HotKey::new(Some(Modifiers::ALT), Code::Space); // Option+Space
    hotkeys.register(ptt).expect("register hotkey");

    let mut tray: Option<TrayIcon> = None;
    let mut status_item: Option<MenuItem> = None;
    let mut settings_id = None;
    let mut quit_id = None;

    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            // Create tray only after the loop has started (required on macOS).
            Event::NewEvents(StartCause::Init) => {
                let status = MenuItem::new("Status: idle", false, None);
                let settings = MenuItem::new("Settings…", true, None);
                let quit = MenuItem::new("Quit", true, None);
                let menu = Menu::new();
                menu.append_items(&[&status, &settings, &quit]).unwrap();
                settings_id = Some(settings.id().clone());
                quit_id = Some(quit.id().clone());
                status_item = Some(status);

                // 16x16 RGBA placeholder icon (solid grey).
                let rgba = vec![128u8; 16 * 16 * 4];
                let icon = Icon::from_rgba(rgba, 16, 16).expect("icon");

                tray = Some(
                    TrayIconBuilder::new()
                        .with_menu(Box::new(menu))
                        .with_icon(icon)
                        .with_title("VA")
                        .with_tooltip("Voice agent")
                        .build()
                        .expect("tray icon"),
                );
            }

            Event::UserEvent(UserEvent::Status(text)) => {
                if let (Some(tray), Some(item)) = (tray.as_ref(), status_item.as_ref()) {
                    tray.set_title(Some(text.as_str()));
                    item.set_text(&text);
                }
            }

            Event::UserEvent(UserEvent::Hotkey(e)) => match e.state() {
                HotKeyState::Pressed if e.id() == ptt.id() => { /* start recording */ }
                HotKeyState::Released if e.id() == ptt.id() => { /* stop recording */ }
                _ => {}
            },

            Event::UserEvent(UserEvent::Menu(e)) => {
                if Some(&e.id) == quit_id.as_ref() {
                    *control_flow = ControlFlow::Exit;
                } else if Some(&e.id) == settings_id.as_ref() {
                    // open settings
                }
            }

            _ => {}
        }
    });
}
```

Compile check: `cargo check` passes (only "unused dependency" warnings in the probe crate).

### Main-thread rules
- Main thread only (macOS AppKit): `EventLoop`, `run`, `TrayIcon` (build, `set_title`, `set_icon`, `set_menu`, `set_tooltip`), `MenuItem` / `Menu` mutation, `GlobalHotKeyManager` (register/unregister), `set_activation_policy`. `TrayIcon` is not `Send`, so keep it in the `run` closure.
- Create the tray **inside** `Event::NewEvents(StartCause::Init)`. tray-icon docs say creating it before the loop runs can break fullscreen apps. The snippet does this.
- `EventLoopProxy<T>` is `Clone` and `Send`. Use it from any thread (tokio, hotkey callback, menu callback). Only `send_event` is thread-safe. Do not call tray methods off the main thread.
- The activation policy is set with `event_loop.set_activation_policy(ActivationPolicy::Accessory)` on a `mut EventLoop` before `run`. It is NOT on the builder. Alternative: `set_dock_visibility(false)`. At runtime, use `EventLoopWindowTargetExtMacOS::set_activation_policy_at_runtime` on the target.

### Crossbeam channels
- `GlobalHotKeyEvent::receiver()`, `MenuEvent::receiver()`, `TrayIconEvent::receiver()` return `&crossbeam_channel::Receiver<_>`.
- Gotcha: calling `X::set_event_handler(Some(f))` STOPS new events going to that channel. The snippet uses handlers that forward into the tao loop with `EventLoopProxy`, so you must not also read the receiver. Choose one approach per type.
- The handler type for `MenuEvent::set_event_handler` is `Option<Arc<dyn Fn(MenuEvent) + Send + Sync>>`, so wrap the closure in `Arc::new`. The other two take a plain `Option<F>`.
- If you prefer polling instead, use `receiver().try_recv()` in `ControlFlow::Poll`. This costs CPU. The proxy approach uses `ControlFlow::Wait`.

### Hotkey press and release
- `HotKey::new(Some(Modifiers::ALT), Code::Space)` is Option+Space. `event.state()` returns `HotKeyState::Pressed` or `Released`. Match `e.id() == hotkey.id()`.
- Gotcha: Option+Space is also how users type a non-breaking space. The global hotkey consumes it system-wide.

## 2. keyring v4 (verified compile; API in `keyring::v1`)

```rust
use keyring::{Entry, Error};

fn set_key(service: &str, user: &str, secret: &str) -> keyring::Result<()> {
    Entry::new(service, user)?.set_password(secret)
}

fn get_key(service: &str, user: &str) -> keyring::Result<Option<String>> {
    match Entry::new(service, user)?.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(Error::NoEntry) => Ok(None),
        Err(e) => Err(e),
    }
}

fn delete_key(service: &str, user: &str) -> keyring::Result<()> {
    match Entry::new(service, user)?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(e) => Err(e),
    }
}
```

- Error variants (`keyring_core::Error`, `#[non_exhaustive]`): `PlatformFailure(PlatformError)`, `NoStorageAccess(PlatformError)`, `NoEntry`, `BadEncoding(Vec<u8>)`, `BadDataFormat(Vec<u8>, PlatformError)`, `BadStoreFormat(String)`, `TooLong(String, u32)`, plus `Invalid(String, String)`, `Ambiguous(Vec<Entry>)`, `NoDefaultStore`, `NotSupportedByStore(String)`. The enum is `#[non_exhaustive]`, so always keep an `Err(e)` arm.
- Other calls: `set_secret(&[u8])`, `get_secret() -> Vec<u8>`, `Entry::store_status()`.
- Gotchas: `Entry::new` returns `NoDefaultStore` if the macOS store failed to initialize. First keychain access may show a macOS prompt. An ad-hoc-signed or rebuilt binary may trigger it again (see section 4). Use `Err(Error::NoEntry)` for "missing", not an unwrap.
- Compiled only (`keyring_probe.rs`). I did NOT run it, to avoid a Keychain prompt.

## 3. directories 6.0.0 paths (ran on this Mac)

```rust
use directories::ProjectDirs;
let pd = ProjectDirs::from("dev", "<name>", "voice-agent").expect("no home dir");
pd.config_dir();  pd.data_dir();  pd.cache_dir();
```

Real output with organization `example` (`cargo run --bin paths_probe`):

```
config_dir     ~/Library/Application Support/dev.example.voice-agent
data_dir       ~/Library/Application Support/dev.example.voice-agent
data_local_dir ~/Library/Application Support/dev.example.voice-agent
cache_dir      ~/Library/Caches/dev.example.voice-agent
preference_dir ~/Library/Preferences/dev.example.voice-agent
state_dir      None   (macOS has no state dir)
```

Gotchas: config and data resolve to the same folder on macOS. Put secrets in the keychain, not in config. `ProjectDirs::from` returns `Option`. Replace `<name>` with your real org. Its value is baked into the paths, so pick it once.

## 4. Packaging as a .app (mic permission, LSUIElement, signing, login item)

### Info.plist keys
Add these to the bundle's `Contents/Info.plist`:
- `LSUIElement` = `<true/>` : background app, no Dock icon (the tao `Accessory` policy also does this at runtime).
- `NSMicrophoneUsageDescription` = a string, e.g. "Records your voice while you hold the hotkey." Without it, macOS kills the app on first mic access. Without a `.app` bundle, TCC has no identity to prompt for.
- `CFBundleIdentifier`, `CFBundleExecutable`, `CFBundlePackageType` = `APPL`, `CFBundleName`, `CFBundleShortVersionString`, `LSMinimumSystemVersion`.

### Bundler status
- `cargo-bundle` 0.12.0 (latest on crates.io, README says "very early alpha"). Config in `Cargo.toml`:

```toml
[package.metadata.bundle]
name = "Voice Agent"
identifier = "dev.example.voice-agent"
icon = ["icons/app.icns"]

[package.metadata.bundle.osx]
minimum_system_version = "13.0"
info_plist_exts = ["packaging/Info.extra.plist"]  # appended raw inside <dict>, so put LSUIElement and NSMicrophoneUsageDescription here
```

  Checked in source: cargo-bundle does NOT emit `LSUIElement` or `NSMicrophoneUsageDescription` itself, so supply them through `info_plist_exts`. Run `cargo bundle --release --format osx`.
- `cargo-packager` 0.11.8 (supports `.app` and `.dmg`). Config:

```toml
[package.metadata.packager]
product-name = "Voice Agent"
identifier = "dev.example.voice-agent"
formats = ["app"]
before-packaging-command = "cargo build --release"

[package.metadata.packager.macos]
background-app = true            # sets LSUIElement
info-plist-path = "packaging/Info.extra.plist"
minimum-system-version = "13.0"
```

  Run `cargo packager --release`. The `macos` table keys `background-app`, `info-plist-path` and `minimum-system-version` are verified against `MacOsConfig` in `config/mod.rs`. I did NOT run `cargo packager` end to end.

Recommendation: cargo-packager, because it has a first-class `background-app` switch. Keep cargo-bundle as a fallback.

### Ad-hoc signing
```sh
codesign --force --deep -s - "dist/Voice Agent.app"
codesign -dv --verbose=2 "dist/Voice Agent.app"   # verify
```
- `-s -` = ad-hoc identity. Apple discourages `--deep`. Prefer signing the inner binary, then the bundle: `codesign --force -s - --identifier dev.example.voice-agent "…/Contents/MacOS/voice-agent"` then `codesign --force -s - "…/Voice Agent.app"`.
- Gotcha: TCC (mic permission) and keychain ACLs key off the signature. Ad-hoc builds may re-prompt after each rebuild. A stable Developer ID fixes that.

### Launch at login
- Simplest: a LaunchAgent plist at `~/Library/LaunchAgents/dev.example.voice-agent.plist` with `Label`, `ProgramArguments` (absolute path to the binary inside the .app), `RunAtLoad` true. Load with `launchctl bootstrap gui/$(id -u) <plist>`.
- Modern: `SMAppService.mainApp.register()` (macOS 13+). Requires the signed `.app` bundle. I did NOT compile this path: it needs `objc2-service-management` or a manual `objc2` message send. Use it only after the bundle is stable.

## 5. clap v4
Latest line: `clap` 4.6.10. Derive snippet (compiled in `cli_probe.rs`):

```rust
use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "voice-agent", version, about)]
struct Cli {
    /// Run without the tray UI
    #[arg(long)]
    headless: bool,
}
// let cli = Cli::parse();
```

## Gotchas (terse)
- Only the main thread touches tao/tray/hotkey objects. Background work sends `UserEvent`s through `EventLoopProxy`.
- Create the tray in `NewEvents(StartCause::Init)`.
- Setting an event handler disables the matching crossbeam receiver. Pick one.
- `set_activation_policy` must be before `run`, and needs `mut event_loop`.
- keyring v4: keep default features. `NoEntry` is an `Err` variant, not a panic.
- Option+Space is consumed globally.
- Ad-hoc signatures reset mic/keychain trust. Plan for Developer ID before shipping.
