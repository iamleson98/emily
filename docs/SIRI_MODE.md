# Siri-style operation — design

Goal: Emily runs as a background menu-bar app (no terminal). The user wakes it by voice
("Hey Emily"), by clicking the menu-bar icon / overlay orb, or by the hotkey; has a natural
back-and-forth; and ends it by voice ("stop", "thanks", "that's all") or by clicking.

## Modes (persisted in config `[assistant] mode`, switchable from the tray)

| mode | mic | what triggers a conversation |
|---|---|---|
| `off` | closed (no orange dot) | nothing (tray shows "Emily is off") |
| `click` | closed until triggered | tray click, orb click, hotkey |
| `wake` (default) | open, wake-word detector only | "Hey Emily", or any `click` trigger |

The wake-word detector runs in its own lightweight capture pipeline (16 kHz, small frames). It
never sends audio anywhere and never feeds the LLM. While a conversation is active the
detector is paused (the conversation capture owns the mic).

## Conversation state machine (extends app/src/orchestrator/machine.rs)

```
Standby ──wake word / click / hotkey──▶ Listening(first)
Listening ──VAD end (end_silence_ms) or max──▶ Transcribing ──▶ Thinking ──▶ Speaking
Speaking ──playback done──▶ FollowUp
FollowUp: mic open, waiting up to `follow_up_secs` (default 8 s) for speech to START
   ├─ speech starts ──▶ Listening(follow-up)  (same session; no wake word needed)
   └─ no speech in time ──▶ Standby  (soft "done" earcon, overlay fades)
Any state ──click orb / tray "Stop" / hotkey tap while not listening──▶ cancel ──▶ Standby
```

- Hold-to-talk on the hotkey keeps working as today (press-and-hold = Listening until release).
- In wake mode the first utterance after the wake word uses VAD endpointing (hands-free).
- **End-of-conversation intents** are detected locally on the transcript *before* the LLM call,
  so they are instant and free: normalized transcript fully matching a small phrase set →
  end the conversation (speak a short ack like "Okay." only for "thank you"/"thanks";
  stay silent for "stop"/"cancel"/"never mind"/"that's all"/"goodbye"/"bye").
  Matching is on the whole utterance (≤ 4 words) so "stop the timer" still goes to the LLM.
  Also accepted while Speaking via the stop path below.
- **Saying "stop" while Emily is speaking**: without echo cancellation the mic hears Emily's
  own voice, so we do NOT run full STT during playback. Instead the wake-word engine (which is
  open-vocabulary or trained on the user's voice) also listens for "Emily, stop" /
  "Hey Emily" during playback; on detection → barge-in (stop audio, go to Listening).
  Self-trigger guard: ignore detections while the currently playing sentence contains the
  word "Emily" (the assistant saying its own name). If echo-cancelled input becomes available
  (VoiceProcessingIO), a later version can allow plain "stop" during playback.
- Follow-up window uses the same capture with VAD; a false start (cough) that yields an
  empty / very short transcript returns to FollowUp once, then Standby.

## Overlay HUD (app/src/overlay/)

Small borderless, transparent, always-on-top, non-activating window at the top-right
(below the menu bar), visible on all Spaces, ~360×96 pt.
- Orb (left, 48 pt): idle-hidden; Listening = pulsing ring driven by `Capture::level()`;
  Thinking = slow rotating gradient; Speaking = gentle wave; Error = brief red flash.
- Text (right, max 2 lines, truncated with …): while Listening "Listening…"; after STT shows
  the heard text in quotes (so the user sees misrecognitions); while Speaking shows the reply
  sentence currently playing. Low-confidence transcripts show a small "?" badge.
- Click on the orb = stop/cancel (or start when hidden via tray). Clicks elsewhere pass through.
- Appears on conversation start, fades out ~1.5 s after returning to Standby.
- Rendering: CPU (softbuffer + tiny-skia + a bundled font via fontdue/ab_glyph), redrawn only
  while visible at ≤ 30 fps; zero cost when hidden.

## Tray menu (updated)

```
● Emily — Listening for "Hey Emily"      (status, disabled)
  Talk now                               (starts a conversation)
  Mode ▸  ✓ Wake word ("Hey Emily")  |  Click / hotkey only  |  Off
  ─────────
  Last: "what is the weather today"      (disabled)
  Open Workspace · Open Memory · Edit Config · Reload Config
  ✓ Start at Login
  ─────────
  Quit Emily
```

## Packaging

`scripts/bundle.sh` → `dist/Emily.app` (LSUIElement, mic usage string, ad-hoc signed, app icon
generated at build time), `javis install` copies it to `/Applications` and registers the login
item (LaunchAgent running the bundle's binary with `run`). The bundle's binary with no
arguments behaves like `javis run`, so double-clicking Emily.app just works. First launch with
no API key opens a small "setup needed" notice in the overlay with the exact command.

## Config additions (`[assistant]`)

```toml
[assistant]
mode = "wake"            # wake | click | off
wake_phrase = "hey emily"
wake_sensitivity = 0.5   # 0..1 (higher = triggers more easily)
follow_up_secs = 8
max_follow_ups = 0       # follow-up turns in a row (0 = unlimited)
idle_unload_secs = 300   # unload whisper + Kokoro after this long idle (0 = never)
overlay = true
end_phrases = ["stop", "cancel", "never mind", "that's all", "thank you", "thanks", "goodbye", "bye"]
```

## Decisions after research (docs/research/wake-overlay.md)

- **Wake word: sherpa-onnx keyword spotter** (already linked statically; no training; ~17 MB
  zipformer KWS model). Use the raw `sherpa-rs-sys` C API for a continuous stream (the safe
  wrapper calls InputFinished per chunk). Keep the FFI in one small module with a local
  `#[allow(unsafe_code)]` and safe wrapper, like javis-stt's logging hook.
  Keywords must be pre-tokenized against the model's tokens.txt: tokenize "hey emily" in Rust
  with greedy longest-match over the vocabulary and also emit a few alternative segmentations
  (e.g. "emilie" and "e mi ly" splits, and measured mishearings such as "pay emily") as extra keyword lines for the same label; tune
  boost score / threshold from `wake_sensitivity`. rustpotter is out (does not build).
- **Overlay: `wry` (system WKWebView) on a tao window** with `with_transparent(true)`,
  no decorations, always-on-top, visible on all workspaces, not focusable, cursor events
  ignored except over the orb. HTML/CSS/JS renders the orb animation and text; Rust pushes
  state via `evaluate_script`. softbuffer is rejected because its macOS backend ignores alpha.
  The webview is created on first show and destroyed after ~60 s hidden to free its memory.
- **Echo-cancelled "stop" during playback** (coreaudio-rs VoiceProcessingIO) is deferred;
  v1 uses the wake word during playback as designed above.
