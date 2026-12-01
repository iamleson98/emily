# Windows: deferred work

Decision (2026-12-01): **macOS first, Windows later.** New work targets macOS, and nothing is
verified on Windows until we come back to it. Code must not make Windows harder later: keep
Windows paths behind clear `cfg`s with a `TODO(windows)` where work is needed, and don't delete
them.

Before this, Windows CI (`.github/workflows/windows.yml`) was green up to `4683174` (`cargo
check --workspace --all-targets`, `cargo test --workspace`). Real-PC checks are in
[`docs/WINDOWS-TEST.md`](../WINDOWS-TEST.md).

## What needs doing when we come back

| Area | Status | What to do |
|---|---|---|
| **UI on gpui** (branch `settings-redesign`) | Built and checked on macOS only. gpui-kit 0.12 pinned; the Windows build needs rc.exe/manifest steps that were not verified. | Push a `windows/**` branch and fix CI. Check on a PC that tray-icon menu/clicks and global-hotkey events arrive on gpui's loop (tray-icon needs a Win32 message pump on the thread that made the icon), that closing the last window doesn't quit (`QuitMode::Explicit`), that the overlay's click-through works, and that Japanese text input (IME) works in Settings. Collect the port session's `TODO(windows)` list here when it lands. |
| **Overlay** | Rebuilt in gpui on macOS (`native.rs` click-through is macOS code). | Windows click-through (`WS_EX_TRANSPARENT` / layered window) and placement. |
| **VOICEVOX voice** (`crates/emily-tts/src/voicevox`) | Download URLs and archive layouts for windows-x64 are pinned and checked, but the install and dlopen have never been run on Windows. | Run `emily models download voicevox` and the ignored voicevox test on a PC; check the DLL search path for `voicevox_onnxruntime` next to `voicevox_core.dll`. |
| **Japanese tutor plugin** (`plugins/japanese`) | Platform-neutral Rust; it uses VOICEVOX for pitch, with a fallback without it. | Confirm the fallback voice: Kyoko is macOS-only, so `ja` falls back to the default voice on Windows. Pick a Windows Japanese voice (e.g. SAPI "Haruka") or require VOICEVOX. |
| **Wake-word sound gate** (`crates/emily-wake/src/gate.rs`) | Platform-neutral. | Re-check its thresholds with a Windows microphone (WASAPI levels and AGC differ). |
| **Plugin system** | Platform-neutral. | Nothing beyond CI. |
| **Installer** (Inno Setup, `windows/installers` history) | Built before the gpui port. | Update for the gpui binary (no WebView2 dependency any more) and the larger dependency tree. |

## Order when we resume

1. Rebase, push `windows/gpui`, get CI green (build + tests).
2. Real-PC pass with `docs/WINDOWS-TEST.md`, extended with: tray and hotkey on gpui, overlay, Settings with IME, VOICEVOX install and voice, tutor practice, and idle CPU with the wake gate.
3. Installer update and release.
