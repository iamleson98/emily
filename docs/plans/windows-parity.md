# Plan: Windows parity

Planned by Fable on 2026-12-02. Goal: Emily works on Windows as well as on macOS. This replaces
the "later" list in [`windows.md`](windows.md).

Rules for all of it:

- macOS behaviour does not change. Shared code changes keep the macOS tests green.
- Nothing is called "done" without proof. Proof is one of: a test that runs on the Windows CI
  runner, or a step in [`docs/WINDOWS-TEST.md`](../WINDOWS-TEST.md) done on a real PC. Each item
  below says which.
- Every delete, uninstall, download and send asks for a spoken yes, as on macOS.
- Free and on-device first. Use what is in the tree: `windows` 0.62, `windows-sys`,
  `windows-registry`, `trash`, `sysinfo`.
- The workspace denies `unsafe`. New Win32 code goes in a few small modules that allow it, each
  with safety notes (as `wasapi_aec.rs` and `overlay/native.rs` do today).

How sure this plan is:

- **Read in source**: stated as fact. I read gpui's Windows backend (`gpui-pre-windows` 0.3.15),
  `trash` 5.4, `whisper-rs-sys` 0.15 and `windows` 0.62.2 in the cargo registry.
- **Not seen**: the failing CI log. `gh` is not installed here and the repo is private, so the
  real `cargo check` errors on Windows are unknown. Batch 0 starts by reading them.
- **Not run**: no Windows code was compiled for this plan. Items marked *(unsure)* are my best
  reading, not a tested fact.

## 1. Parity matrix

Status: **works** (code exists and CI covered it before the gpui port), **partial**, **missing**,
**impossible**. "PC" means only a real PC can prove it.

### 1.1 Build, shell and windows

| Feature | Status | Where | Windows design and proof |
|---|---|---|---|
| gpui build | **broken now** | `Cargo.toml` (gpui-kit 0.12), `app/build.rs` | Read in source: `gpui-pre` has `windows-manifest` on by default and compiles `gpui.rc` (manifest only) with `rc.exe`; the runner has it. Our `winres` adds the icon and version info, no manifest, so the two should not clash *(unsure: a duplicate-resource link error is possible; if so drop `winres` and put the icon in one `.rc` built with `embed-resource`)*. HLSL shaders are compiled with `fxc.exe` **only in release builds**; debug builds compile them at run time. So `cargo check` does not prove the release build: CI needs a release build job. Proof: CI. |
| Event loop + tray + hotkey | partial, unproven | `app/src/shell.rs`, `app/src/tray.rs` | Read in source: gpui's loop is `GetMessageW(&mut msg, None, 0, 0)` + `DispatchMessageW`, so it pumps every window of the main thread, also the hidden windows of `tray-icon` and `global-hotkey` made in the launch callback. Should work as is. Proof: CI smoke test (see Batch 1) *(unsure the runner allows it)*, then PC. |
| `QuitMode::Explicit` | should work | `shell.rs` | Read in source: `Explicit` returns false for "quit on last window" on every system. Proof: CI smoke test closes the Settings window and checks the process lives. |
| `leave_now` | partial | `shell.rs:115` | `_exit` links with the MSVC runtime, but on Windows it still runs `DllMain` detach of every DLL (ONNX Runtime, sherpa), which is the crash it is there to avoid. Windows version: `TerminateProcess(GetCurrentProcess(), 0)` (`windows-sys`, `Win32_System_Threading`). Logs are flushed first, as today. Proof: CI smoke test exits with code 0 inside the time limit. |
| Overlay: click-through, topmost, no-activate | **missing** (`SUPPORTED = false`) | `app/src/overlay/native.rs` | Read in source: gpui's `PopUp` window is already `WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP`, and gpui answers `WM_MOUSEACTIVATE` with "activate". Add a `cfg(windows)` `imp`: `SetWindowLongPtrW(GWL_EXSTYLE, old | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE)`; show with `ShowWindow(SW_SHOWNOACTIVATE)`, hide with `SW_HIDE`; pointer from `GetCursorPos` divided by `scale`. *(Unsure: a layered window on a DirectComposition swap chain may draw nothing or lose transparency.)* Fallback if it does: no full-screen transparent window; size the window to the card only, still no-activate. Proof: CI can read the styles back with `GetWindowLongPtrW`; **looks and click-through are PC only**. |
| IME in Settings | should work | gpui | Read in source: gpui handles `WM_IME_STARTCOMPOSITION` / `WM_IME_COMPOSITION`. PC only. |
| Setup window | partial | `app/src/gui/setup_view.rs:886`, `setup_model.rs`, `gui/tasks.rs`, `app/src/errors.rs:128` | The Microsoft step is drawn but never tried. Wording: "system tray" and the key store name come from `init.windows` / `init.keystore`; `MIC_SETTINGS` already has Windows words ("Settings, Privacy and security, Microphone") but must also say "and turn on *Let desktop apps access your microphone*". Add a "Open microphone settings" button that opens `ms-settings:privacy-microphone`. Proof: model tests with `windows: true` run on CI (they are plain Rust); looks are PC only. |
| Folder picker | works, unproven | `gui/tasks.rs:249` | PowerShell `FolderBrowserDialog`. PC only. |
| Preview tool (`--features preview`) | **won't do now** | `app/src/gui/preview.rs` | It renders off screen with Metal. gpui's Windows renderer has no off-screen test mode that I found. It is a developer tool; it stays macOS only. Revisit if gpui adds one. |
| Login item, `emily install`, key store, single instance, console hiding | works | `app/src/cli/login_item/windows.rs`, `install_cmd/windows.rs`, `instance.rs`, `platform.rs` | Covered by unit tests on CI. PC: steps 1.1–1.4 of the test doc. |
| Notifications | check | `app/src/orchestrator/notify.rs` (13 cfg sites) | Read in Batch 1 and add a CI test for the Windows path. |

### 1.2 Sound and speech

| Feature | Status | Where | Windows design and proof |
|---|---|---|---|
| Microphone, speaker, device list | works | `crates/emily-audio` (cpal WASAPI) | The CI runner may have **no audio devices**: tests must accept an empty list and check for a clean `NoInputDevice` error, not a panic. Real sound is PC only. |
| Echo cancellation | works in code, unproven | `crates/emily-audio/src/wasapi_aec.rs`, `wasapi_glue.rs` | Windows 11 communications streams with the driver's echo canceller; falls back to the plain microphone when none. Pure parts are tested everywhere. PC: steps 2.4–2.7. |
| Headset barge-in | works in code, unproven | `crates/emily-audio/src/devices.rs`, `barge.rs` | Device names differ on Windows ("Headset (WH-1000XM4 Hands-Free AG Audio)"). Add Windows name samples to the tests (CI). Behaviour is PC only. |
| Whisper speed | partial (CPU only) | `crates/emily-stt/Cargo.toml` | **Choice: ship CPU first, add Vulkan as a second step.** CUDA is NVIDIA only and needs about 500 MB of libraries; DirectML is not supported by whisper.cpp. Vulkan works on NVIDIA, AMD and Intel. Step 1 (Batch 1): CPU build with fixed flags. Read in source: `whisper-rs-sys` passes `GGML_*` environment variables to CMake, so the release job sets `GGML_NATIVE=OFF`, `GGML_AVX2=ON`, `GGML_AVX512=OFF` — otherwise the exe is built for the CI machine's CPU and can crash with "illegal instruction" on other PCs *(unsure of the exact flag names; check the CMake log)*. Step 2 (Batch 5): cargo feature `stt-vulkan` (`whisper-rs/vulkan`), built in CI with the Vulkan SDK. Risk: the exe then imports `vulkan-1.dll`; a PC without it would not start. Fix with `/DELAYLOAD:vulkan-1.dll` and a check before `use_gpu(true)` *(unsure it is enough)*. It becomes the default only after a PC test without a GPU driver. **Targets** for a 5-second sentence with `large-v3-turbo-q5_0`: CPU (6 cores, 2020 or newer) 2.5 s or less; Vulkan with any separate GPU 1.0 s or less. If the CPU is slower than 4 s, Setup suggests the `small` model. These numbers are goals, not measurements. The installer ships no model; `emily models download` gets it, as on macOS. |
| Kokoro voice | works | `crates/emily-tts/src/kokoro.rs` | Shared sherpa-onnx DLLs next to `emily.exe`. PC: step 6 speed numbers. |
| VOICEVOX | partial, never run | `crates/emily-tts/src/voicevox/{install,ffi}.rs` | Read in source: the core DLL is loaded by full path and the ONNX Runtime by a full path given to `voicevox_onnxruntime_load_once`, so no DLL search path is involved for it. The core DLL's own imports (C++ runtime) are next to `emily.exe`. Proof: a CI job (manual trigger) that runs `emily models download voicevox` and the ignored voicevox test — it downloads a few MB plus the dictionary; no speaker needed. |
| System voice; Japanese without Kyoko | partial | `crates/emily-tts/src/system.rs`, `routed.rs:582`, `app/src/gui/settings_pages.rs:284` | Today: SAPI (`System.Speech`) through PowerShell. A Japanese SAPI voice (Haruka) exists only when the Japanese language pack is installed. Design: (1) Settings on Windows shows "Windows Japanese voice" with the value `system:ja`, not `system:Kyoko`; (2) `pick_system_voice` already picks by locale; (3) add OneCore voices (Ayumi, Ichiro, Sayaka) through WinRT `Windows.Media.SpeechSynthesis` in the `windows` crate (safe calls) *(unsure: needs `Media_SpeechSynthesis` and `Storage_Streams` features; not compiled)*; (4) when no Japanese system voice is installed, fall back to Kokoro's Japanese voice, not to an English voice reading Japanese, and say so once in the log and in Settings. Proof on CI: SAPI lists at least one voice and writes a WAV with sound in it (no speaker needed) *(unsure the runner image has David/Zira)*; the no-Japanese fallback is a pure test. Voice quality is PC only. |
| Wake word and sound gate | works | `crates/emily-wake/src/gate.rs` | Platform-neutral. Thresholds (`OPEN_ABOVE_FLOOR_DB` 6, `MIN_OPEN_DB` -65) were tuned on Mac microphones; Windows drivers add their own gain control. No code change planned; PC test with `emily wake calibrate` and idle CPU. If it fails, make the two values config keys. |
| Voice check (speaker id) | works | `crates/emily-voiceid` | PC: step 2.3. |
| Japanese pronunciation scoring | **missing** | `plugins/japanese/src/score/mod.rs:115`, `score/ort.rs` | It bails on Windows. Design: load `onnxruntime.dll` (already next to `emily.exe` for sherpa) with `libloading` and the same C API calls as `ort.rs`. Proof: CI test that loads the DLL and runs the tiny test model already used on macOS. |

### 1.3 Tools

| Feature | Status | Where | Windows design and proof |
|---|---|---|---|
| Computer control (apps, media, volume, appearance, clipboard, screen, links, power) | works | `tools/win/control/*` vs `tools/mac/control/*` | Same tool names. Fixed PowerShell scripts; values only through `EMILY_*` variables. Scripts cannot run on macOS; CI can run the harmless ones (clipboard round trip, list apps, volume read) — add them. PC: section 4. |
| `ui_look` / `ui_act` | works | `tools/win/ui/*` | UI Automation. Policy and engine tests run everywhere. PC: 4.8. |
| Calendar, reminders, notes, contacts, mail draft | works | `tools/msgraph/*` | Microsoft Graph. Needs the user's own app registration. PC: section 5. |
| iMessage/SMS, Apple Shortcuts | **impossible** | `tools/mac/productivity/messages*.rs`, `mac/control/shortcuts.rs` | No Windows counterpart. Not offered. (Phone Link has no API.) |
| File tools, protected paths | works, **thinly tested** | `file_ops.rs`, `files.rs`, `platform_paths.rs`, `search.rs`, `project.rs` | Windows rules exist (`AppData` protected, device names, streams, UNC, junctions). But the test modules of `file_ops.rs`, `search.rs` and `project.rs` are `#[cfg(all(test, unix))]`, so **none of them run on Windows CI**. Batch 2 ports them (replace `/bin/...` and `symlink` uses; junction tests with `mklink /J`). |
| Delete to Recycle Bin + undo | partial | `file_ops.rs:1003`, `undo.rs:513` | Delete works (`trash::delete`). Undo cannot put it back: the place in the bin is not known, so Emily only says "open the Recycle Bin". Design: after the delete, find the item with `trash::os_limited::list()` (same original folder and name, newest) and keep its id; undo calls `trash::os_limited::restore_all`. Read in source: both exist for Windows, and `restore_all` refuses when something is already at the old place. Run every `trash` call on its own short-lived thread: the crate panics if COM was started differently on a reused thread. Proof: CI round trip in `C:\emily-test-tmp` (delete, see it is gone, undo, same bytes back) *(unsure the runner's service account has a Recycle Bin; if not, PC only)*. |
| `disk_usage` | **missing** | `tools/care/disk_usage.rs`, `walk.rs`, `files.rs` | See 1.4. |
| `cleanup` | **missing** | `tools/care/cleanup.rs` | See 1.4. |
| `download` | **missing** | `tools/care/download.rs` | See 1.4. |
| `uninstall_app` | **missing** | `tools/care/uninstall.rs` | See 1.4. |
| Office files (`make_xlsx`, `make_docx`, read xlsx/docx/csv) | works | `tools/office/*` | Pure Rust. Tests run on CI. |
| `read_doc`: PDF | **missing** | `tools/pdf.rs:134` | macOS uses PDFKit. Windows: add the pure-Rust `pdf-extract` crate for `cfg(not(target_os = "macos"))` only (macOS keeps PDFKit) *(unsure of its quality on Japanese PDFs; test with the fixtures)*. For a scanned PDF (no text found) say so; a later step can render pages with `Windows.Data.Pdf` and read them with the Windows OCR that `screen_read` uses. Proof: CI reads the PDF fixtures. |
| `read_doc`: .doc, .rtf, .odt | **missing** | `tools/office/read.rs:553` | macOS uses `textutil`. `.odt` and `.rtf`: small pure-Rust readers (odt is a zip with `content.xml`, we already have `zip` and `quick-xml`; rtf needs a small text stripper). Old binary `.doc`: **won't do** without Word; say "save it as .docx". Proof: CI. |
| `make_pdf` | works, unproven | `tools/pdf.rs:224` | Today: headless Edge (always installed), found first. When the macOS WebKit helper lands, the Windows twin is a helper process using WebView2 `PrintToPdfAsync` (`webview2-com`; the WebView2 runtime is part of Windows 11 and of current Windows 10). Keep headless Edge as the fallback. Proof: CI makes a PDF with Edge and reads it back *(unsure Edge headless runs on the runner; likely)*. |
| `run_command` | works | `run_command.rs`, `command_policy_ps.rs` | PowerShell 5.1. Policy tests are pure and run everywhere. 26 process tests are `cfg(unix)`; 7 are `cfg(windows)`. Add Windows twins for timeout, cancel and tree-kill. |
| Command policy (PowerShell, cmd) | partial | `command_policy_ps.rs` | Deny list is broad but I found no rule for these download-and-run or persistence programs: `certutil -urlcache`, `bitsadmin /transfer`, `mshta`, `regsvr32 /i:`, `rundll32` with a URL or script, `schtasks /create`, `msiexec /i` with a URL, `Clear-RecycleBin`, `fsutil`, `dism`, `net user`. Today they ask the user (not silent), which is safe but weaker than the zsh policy. Add deny rules for the download-and-run ones; the rest stay ask-first. Proof: pure tests on every system. |
| Egress guard, trust | works | `trust.rs`, `tools/mod.rs:1365` | Platform-neutral. The test that checks which tools count as private is macOS-only; add the Windows list (`clipboard_read`, `screen_read`, `screen_context`, `ui_look`, `notes_*`, `calendar_events`). |
| Batch 4: `edit_file`, `search_files` | should work | main checkout: `file_ops.rs`, `files.rs`, `dev_tools.rs` | Pure Rust on the same path rules. Needs CRLF tests (edits must keep `\r\n`) on CI. |
| Batch 4: git tools | partial | main checkout: `dev_tools.rs:386` | `safe_git` sets `PATH` to `/usr/bin:/bin:...`. Windows: find `git.exe` (`%ProgramFiles%\Git\cmd`, then `PATH`), keep the same closed list of sub-commands and `GIT_CONFIG_GLOBAL` empty (`NUL`). Proof: CI (git is on the runner). |
| Batch 4: `coding_agent` as a job | should work | `coding_agent.rs` | Tree kill uses `taskkill /T /F`. Tests are `cfg(unix)` (`/bin/echo`, `/bin/sh`); add Windows twins with `cmd.exe /c` and `ping -n` as the sleeper. Better kill: a Job Object (shared with the sandbox code below). |
| Batch 4: `run_check` | **missing** (refuses, by design) | main checkout: `sandbox.rs:814` | See 1.5. |
| System status | works | `system_status.rs` | sysinfo. CI. |

### 1.4 Computer care on Windows

`tools/care` is compiled only on macOS. It uses `std::os::unix` in `walk.rs`, `files.rs`,
`projects.rs`, `cleanup.rs`, and macOS programs (`osascript`, `mdls`, `plutil`, `xattr`, `brew`).

Structure (macOS code moves, it does not change):

- `care/meta.rs` (new, shared): one small trait-free API — `disk_bytes(meta, path)`,
  `volume_id`, `file_id`, `link_count`, `is_cloud_placeholder`. The unix half is today's code.
  The Windows half: size from `Metadata::len()`; a file with `FILE_ATTRIBUTE_OFFLINE`,
  `RECALL_ON_OPEN` or `RECALL_ON_DATA_ACCESS` (OneDrive "online only") counts as 0 bytes on disk
  and is **never opened** (opening downloads it); reparse points are never followed. Link
  counts and file ids need `GetFileInformationByHandle`; call it only inside folders known to
  hold hard links (`node_modules`, the pnpm store), so normal walks stay fast.
- `care/mod.rs`: `Care::system` gets a Windows constructor; `running_apps` uses `sysinfo`
  processes (name and exe path); `spotlight_dates` returns `None` (no such index).
- `care/catalogue_mac.rs` / `care/catalogue_win.rs`: the fixed clean-up lists.
- `care/uninstall_win.rs`, `care/mark_win.rs` (Mark of the Web).
- `care/runner.rs`: Windows search folders; `.cmd` shims (`pnpm`, `scoop`) are started by Rust
  through `cmd.exe` with constant arguments only.
- The testkit's fake home gets Windows folders (`AppData/Local`, `AppData/Roaming`).

**disk_usage**: free and total of the drive (`sysinfo`, by drive letter), the 12 largest folders
under the home folder (`AppData` shown as one line, never listed inside), other drives named with
their free space, and what `cleanup` could free. Things reported but never offered: `WinSxS`,
`Windows.old`, the hibernation and page files, the WSL and Docker disk files, the Windows Update
cache.

**cleanup** catalogue (ids fixed in code; every one asks first with the measured size):

| id | What | How |
|---|---|---|
| `user_temp` | `%LOCALAPPDATA%\Temp`, files older than 7 days | delete; skip files in use |
| `crash_dumps` | `%LOCALAPPDATA%\CrashDumps`, `Microsoft\Windows\WER\ReportArchive` and `ReportQueue` | delete |
| `browser_caches` | `Cache`, `Code Cache`, `GPUCache` of Edge, Chrome, Brave; Firefox `cache2` | delete, only when that browser is not running; never profiles, cookies or history |
| `app_caches` | a short allowlist: VS Code `Cache`/`CachedData`, Slack, Discord, Teams, Spotify cache folders | delete, only when the app is not running |
| `dev_caches` | npm, pip, yarn, Gradle, cargo registry cache, NuGet (`dotnet nuget locals all --clear`), Go (`go clean -cache`) | delete or the tool's own command |
| `pnpm_store` | `pnpm store prune` | command |
| `project_builds` | old `target`, `node_modules`, `.next`, `bin`/`obj` with a project file beside | shared code (`projects.rs`) |
| `old_logs` | fixed log folders, older than 30 days | delete |
| `docker` | `docker system prune` (never volumes) | command |
| `scoop` | `scoop cleanup *`, `scoop cache rm *` | command |
| `old_downloads` | `Downloads`, not changed for 90 days | Recycle Bin, with undo. Windows often does not record "last opened", so use the newest of created/modified/accessed and be careful. |
| `recycle_bin` | everything in the bin | `trash::os_limited::purge_all`; says it cannot be undone |

Never touched by hand: `C:\Windows` (so never `WinSxS`, `SoftwareDistribution`, `Installer`),
`Program Files`, `ProgramData`, the registry. For those Emily offers, after a yes, to **open**
Storage Sense (`ms-settings:storagesense`). She does not run DISM: it needs administrator
rights, and Emily never raises her rights.

**download**: the shared code stays (https only, public hosts, 20 GB cap, never overwrite, never
run). Windows parts: (1) the finished file gets the Mark of the Web — the stream
`<file>:Zone.Identifier` with `[ZoneTransfer]`, `ZoneId=3`, `HostUrl=<url>` — so SmartScreen and
Office check it; (2) Emily's own `.part` files are marked with a stream `<file>:Emily.Part`
(macOS uses an xattr) and only those are swept; (3) a drive without streams (FAT, exFAT): the
download still works but the answer says the file could not be marked.

**uninstall_app**:

- List from the registry `Uninstall` keys (HKLM 64-bit, HKLM `WOW6432Node`, HKCU) with
  `windows-registry` (safe API): `DisplayName`, `Publisher`, `InstallLocation`,
  `UninstallString`, `QuietUninstallString`, `WindowsInstaller`, `EstimatedSize`. Skip
  `SystemComponent = 1`, entries with a `ParentKeyName` (updates), and entries with no
  uninstall command. Store apps: a fixed PowerShell script (`Get-AppxPackage`), skipping
  frameworks and non-removable ones.
- Refuse: Windows parts and drivers, Emily herself (her Inno Setup id), an app that is running
  (a process whose exe is under `InstallLocation`).
- Always ask. The question says: this runs the app's own uninstaller, it cannot be undone, and
  the uninstaller may show its own windows.
- How: `winget uninstall --id <id> --exact --silent --disable-interactivity` when winget knows
  the app; else `msiexec /x {GUID} /qb` for MSI; else the `UninstallString`, split into program
  and arguments by code (no shell), and only if the program exists and is an `.exe`. Store
  apps: `Remove-AppxPackage`.
- If Windows says administrator rights are needed (error 740): Emily does not raise her rights.
  She says so and offers to open Settings › Apps (`ms-settings:appsfeatures`).
- Leftovers, after the uninstaller ended and the app is really gone: exact-name folders in
  `%APPDATA%`, `%LOCALAPPDATA%`, `%LOCALAPPDATA%\Programs` and the Start Menu folder go to the
  Recycle Bin as one undo group. Exact match only (`<DisplayName>` or
  `<Publisher>\<DisplayName>`), never a guess. `ProgramData` and registry leftovers are named
  but not removed.

Proof on CI: registry listing against a fake key the test writes under HKCU and removes; parsing
of uninstall strings (pure); stream writing and reading on `C:` (NTFS); the catalogue against a
fake home; the whole ask-then-act flow with the fake runner, as on macOS. **PC only**: a real
uninstall, a real Store app, SmartScreen reacting to a marked file, real sizes.

### 1.5 `run_check` sandbox on Windows

The seam exists: `CheckRunner` in `run_check.rs`; `SandboxRunner::run` is per system. New file
`tools/sandbox_win.rs` (allows `unsafe`, all Win32 in it). The APIs are all present in
`windows` 0.62.2 (checked: `Security::Isolation`, `Security::Authorization`,
`System::JobObjects`, `System::Threading`).

1. **AppContainer with no capabilities.** `CreateAppContainerProfile("Emily.Check", …)`, or
   `DeriveAppContainerSidFromAppContainerName` if it exists. Start the program with
   `CreateProcessW` + `STARTUPINFOEX` + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`
   (capability count 0). No capability means: no internet, no local network, no loopback. The
   token is low integrity, so it cannot write anywhere the user has not granted.
2. **Job Object.** Created first; the process starts suspended, is put in the job, then
   resumed. Limits: kill on close, active process limit, memory limit, UI limits (no clipboard,
   no desktop switching, no exit-Windows). Closing the job handle kills everything the check
   started — better than `taskkill`.
3. **Files.** An AppContainer process can read `C:\Windows` and `Program Files` (they grant
   "ALL APPLICATION PACKAGES") but nothing in the user's profile. So secrets (`.ssh`, browser
   data, `AppData`) are closed without a deny list. Emily grants the container's SID, by ACL:
   read+write on the workspace and a private temp folder; read+execute on the toolchains
   that exist (`~\.cargo`, `~\.rustup`, `~\go`, `%LOCALAPPDATA%\Programs\Python`, the nvm or
   fnm folder, `~\.bun`). Grants are recorded in a state file and stay (they only help a
   process inside this container, which only Emily starts); `emily doctor` can remove them.
   A workspace on a drive without ACLs (FAT, exFAT, most network drives) is **refused**.
4. **Environment.** Same keep-list idea as macOS, with Windows names (`SystemRoot`, `PATH`,
   `TEMP`, `USERPROFILE`, `CARGO_HOME`, …); `TEMP`/`TMP` point at the private folder.
5. **Proof before every run.** After `CreateProcessW` and before resume, read the child's
   token: `TokenIsAppContainer` must be true and `TokenCapabilities` empty. If anything in
   steps 1–3 fails, **the check is refused** with the same words as macOS ("it never runs
   without the sandbox"). There is no unsandboxed path in the code.
6. **No shell**, as on macOS. `npm`, `pnpm` and `yarn` are `.cmd` files on Windows; resolve
   them to `node.exe` plus their JS entry file, or refuse with a clear message. `python3`
   maps to `python.exe` / `py.exe`.

Honest risks *(all unsure until CI runs them)*: some tools may not work inside an AppContainer
— MSVC's `link.exe` and `mspdbsrv` use services and named objects, `cargo` reads the registry
for Visual Studio, Go wants its cache folder. The CI runner has Rust, Go, Node and Python, so CI
can prove each: a tiny project per tool, built and tested inside the container. A tool that
cannot run in the container is listed as "not supported on Windows yet" — it is never run
outside it. Setting ACLs on a big workspace takes time the first time (inherited to every file).

CI tests (live, on the runner): the token check; `curl.exe https://example.com` inside fails;
reading a canary file in the user profile fails; writing in the workspace works; writing beside
the workspace fails; a child that starts a grandchild — both die when the job closes; the time
limit kills the tree; the refusal message when the profile cannot be made (fault injected).

### 1.6 Installer and CI

| Feature | Status | Where | Design and proof |
|---|---|---|---|
| Inno Setup installer | works for the old build | `installer/windows/emily.iss`, `.github/workflows/release.yml` | The gpui exe needs no WebView2 and no extra runtime files beyond what is staged (exe, speech DLLs, C++ runtime) *(unsure: confirm with `dumpbin /dependents` in CI)*. Add: the Vulkan build's delay-load check (Batch 5); remove the AppContainer profile and ACL grants on uninstall (`emily doctor --remove-sandbox` called from `[UninstallRun]`). Per-user, no administrator rights — keep. Unsigned: SmartScreen will warn; code signing costs money, so it is a user decision, not planned here. |
| Installer proof | none today | `release.yml` | CI job: build the installer, install with `/VERYSILENT /CURRENTUSER`, run `emily.exe --version` and `emily doctor` from the installed folder, check the Run key, uninstall, check the folder is gone. All on the runner. |
| CI | check/clippy/test, failing | `.github/workflows/windows.yml` | Add: release build (proves `fxc` shaders and `rc.exe`), the smoke test, the installer job, a manual VOICEVOX job. Keep `--keep-going` and the annotations. |
| Model folder | note | `crates/emily-core/src/paths.rs:39` | Models (about 1 GB) live in `%APPDATA%` (Roaming). In companies with roaming profiles this is copied at every sign-in. Better: `%LOCALAPPDATA%`. Not planned (needs a move step); listed so the user can decide. |

## 2. Batches

Order matters: nothing after Batch 0 can be proven until CI is green.

### Batch 0 — CI green (check, clippy, test)

- Push `windows/parity`. Read the annotations (`scripts/ci-annotate.py`) for the real errors.
- Expected trouble (guesses): the gpui build (`rc.exe`, resource clash with `winres` in
  `app/build.rs`), code that only compiled on macOS after the gpui port (`app/src/shell.rs`,
  `app/src/overlay/*`, `app/src/gui/*`), clippy `-D warnings` for unused items on Windows
  (`#[cfg_attr(not(target_os = "macos"), allow(dead_code))]` only where a Windows use is planned).
- Fix with `cfg`s only; no behaviour change on macOS.
- Add a **release build** step (`cargo build --release -p emily`) so shaders and resources are
  proven at every push, and `emily.exe --version`.
- Files: `.github/workflows/windows.yml`, `app/build.rs`, `app/Cargo.toml`, whatever the log names.
- Proof: the workflow is green. Nothing is PC-only here.

### Batch 1 — Shell, overlay, Setup, speech basics

- `app/src/shell.rs`: `leave_now` with `TerminateProcess` on Windows.
- `app/src/overlay/native.rs`: the Windows `imp`; `SUPPORTED` true on Windows. `app/Cargo.toml`:
  `windows-sys` features `Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_System_Threading`.
- `app/src/gui/setup_view.rs`, `setup_model.rs`, `tasks.rs`, `app/src/errors.rs`: Microsoft step
  checked, wording, the microphone settings button.
- `app/src/gui/settings_pages.rs`, `crates/emily-tts/src/routed.rs`, `system.rs`: `system:ja`
  on Windows, Kokoro fallback for Japanese, OneCore voices.
- `plugins/japanese/src/score/{mod,ort}.rs`: ONNX Runtime from the DLL.
- `.github/workflows/release.yml`: `GGML_NATIVE=OFF` and friends.
- A hidden `emily run --smoke <seconds>` mode (or an ignored integration test): start the
  shell, make the tray icon, register the hotkey, open and close Settings, show the overlay,
  read its window styles back, leave. It writes a small JSON report that CI checks.
- CI proof: the smoke report (process stayed alive after the last window closed, exit code 0,
  overlay styles set, hotkey registered); SAPI WAV test; scoring model test; Setup model tests
  with `windows: true`; audio tests pass with zero devices.
- PC only: tray clicks and menu, the hotkey really firing, overlay looks and click-through,
  IME, the Microsoft sign-in, all sound.

### Batch 2 — Files: tests, Recycle Bin undo, documents

- Port the unix-only test modules: `file_ops.rs`, `search.rs`, `project.rs`, the `cfg(unix)`
  tests of `run_command.rs` and `coding_agent.rs` (shared helpers in `crate::testutil` for "a
  program that prints", "a program that sleeps", "make a link").
- `file_ops.rs` (`move_to_trash`), `undo.rs`: bin item id and `restore_all`; wording says
  "Recycle Bin". `crates/emily-agent/Cargo.toml`: nothing new.
- `pdf.rs` (`extract_text` for non-macOS), `office/read.rs` (`.odt`, `.rtf`), `Cargo.toml`
  (`pdf-extract`, Windows and Linux only).
- `command_policy_ps.rs`: the new deny rules. `tools/mod.rs`: the private-sources test on Windows.
- CI proof: all of the above are tests on the runner, including the Recycle Bin round trip and
  a `make_pdf` → `read_doc` round trip with Edge.
- PC only: step 3 of the test doc with a voice.

### Batch 3 — Computer care

- `care/meta.rs`, `care/mod.rs`, `care/walk.rs`, `care/files.rs`, `care/projects.rs`,
  `care/runner.rs`, `care/report.rs`: the split described in 1.4.
- New: `care/catalogue_win.rs`, `care/uninstall_win.rs`, `care/mark_win.rs`.
- `tools/mod.rs:22,730`: compile and register `care` on Windows; update the pack tests
  (`mod.rs:1142`, `1277`). `crates/emily-agent/Cargo.toml`: `windows-registry`, `windows`
  (file information) for Windows.
- macOS guard: the macOS test files (`cleanup_tests.rs`, `disk_usage_tests.rs`,
  `download_tests.rs`, `uninstall_tests.rs`) must pass unchanged.
- CI proof: listed at the end of 1.4.
- PC only: listed at the end of 1.4.

### Batch 4 — Tested code (after the macOS Batch 4 is committed)

- `tools/sandbox_win.rs` (new), `tools/sandbox.rs` (the Windows `run`, shared Job Object
  helper), `check_plan.rs` (program names on Windows, `.cmd` shims), `dev_tools.rs` (git on
  Windows), `coding_agent.rs` and `run_command.rs` (Job Object for tree kill).
- `app/src/cli/doctor.rs`: a line that says whether the sandbox works here, and
  `--remove-sandbox`.
- CI proof: the live sandbox tests in 1.5, plus one real `cargo test`, `go test`, `pytest` and
  `node --test` of a tiny project inside the container. Each tool that fails is marked
  unsupported, with the reason, in this file.
- PC only: a real `deep_work` coding job by voice; behaviour with antivirus software running.

### Batch 5 — Speed and installer

- `crates/emily-stt/Cargo.toml` + `app/Cargo.toml`: feature `stt-vulkan`; delay-load; the GPU
  check before `use_gpu(true)`.
- `installer/windows/emily.iss`, `.github/workflows/release.yml`: the installer job, the
  sandbox clean-up on uninstall, the manual VOICEVOX job.
- `make_pdf` WebView2 helper, if the macOS WebKit helper has landed by then.
- CI proof: both builds compile; the installer round trip; the CPU build starts on the runner.
- PC only: every speed number; that the Vulkan build starts on a PC with no GPU driver.

### Batch 6 — Real-PC pass

- The user runs `docs/WINDOWS-TEST.md` (updated from section 3). Fixes go back through CI.
- Only after this pass may anything be called "works on Windows".

### Won't do, and why

| Item | Why |
|---|---|
| iMessage/SMS, Apple Shortcuts | No Windows counterpart. |
| Old binary `.doc` | Needs Word or a large converter. Emily says "save it as .docx". |
| Preview tool on Windows | gpui has no off-screen renderer there; developer tool only. |
| Cleaning `WinSxS`, Windows Update files, running DISM | Needs administrator rights and can break Windows. Emily opens Storage Sense instead. |
| Raising rights (UAC) for an uninstall | Emily never raises her rights; she opens Settings › Apps. |
| CUDA and DirectML builds | NVIDIA only and very large; not supported by whisper.cpp. Vulkan covers all three GPU makers. |
| Code signing | Costs money every year; a user decision. |
| Windows on ARM | VOICEVOX and the sherpa binaries are pinned for x64 only. |

## 3. Real PC only (for `docs/WINDOWS-TEST.md`)

Shell and windows
- The tray icon shows; left click talks; right click opens the menu; each menu item works.
- The hotkey starts and stops listening, also while another app is in front.
- Closing Settings does not quit Emily. "Quit" ends the process within 8 seconds, with no crash dialog.
- The overlay: visible, on top, see-through, clicks go to the app under it, it never takes
  focus (type in Notepad while it shows), right place on a second screen and at 150 % scaling.
- Japanese typing (IME) in every Settings text field.
- Setup from a clean user account: every step, the Microsoft step, the microphone message and
  its button.

Sound
- Microphone works after Windows asks; the message when access is off.
- Wake word hit rate and false wakes; idle CPU with the gate (Task Manager, 10 minutes).
- Echo: speakers without headset, she does not stop herself (log says which echo path).
- Bluetooth headset: barge-in, and no drop to phone-call sound quality while she is silent.
- Whisper: time for a 5-second sentence (log line), CPU build; later the Vulkan build, with
  and without a GPU.
- Kokoro speed numbers (step 6). VOICEVOX install and voice. The Japanese system voice, and the
  fallback on a PC with no Japanese voice. Tutor practice with scoring.

Tools
- Section 3 (files, undo, Recycle Bin "put back" really restores) and section 4 (computer
  control) of the test doc, by voice.
- `disk_usage` numbers against Explorer's; a OneDrive folder with online-only files is not
  downloaded by the scan.
- `cleanup`: each item, with the browser open and closed; sizes before and after.
- `download`: a file is marked (Properties shows "This file came from another computer");
  SmartScreen reacts to a downloaded `.exe`.
- `uninstall_app`: a per-user app, a per-machine app (expects the Settings hand-off), an MSI
  app, a Store app, a running app (refused); leftovers go to the bin and undo brings them back.
- `make_pdf` and `read_doc` with Japanese text.
- `run_check` in a real project (Rust and one other language); with Defender on; the refusal
  on a USB stick (exFAT).
- Microsoft account tools (section 5).

Install
- The installer on a clean Windows 10 and Windows 11: no missing-DLL error, SmartScreen text
  noted, start at sign-in works, uninstall leaves nothing but the data folder it asks about.
