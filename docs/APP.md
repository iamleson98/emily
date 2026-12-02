# App crate (`emily` binary) — specification

## CLI (clap derive)

```
emily                      # = emily run (this is what Emily.app does when opened)
emily run [--no-tray]      # menu-bar app: wake word, click, global hotkey (default). --no-tray: no menu-bar icon, logs to stderr
emily install [--bundle P] # copy Emily.app to /Applications (else ~/Applications) and start it at every login
emily listen               # terminal voice mode: press Enter to start/stop talking (no hotkey, no tray). For debugging and first-run testing.
emily chat [--speak]       # text REPL through the same agent (memory, tools). --speak also plays the answer.
emily ask <TEXT>... [--speak]   # one-shot text question; streams answer to stdout
emily say <TEXT>...        # TTS test
emily transcribe <WAV>     # STT test; prints transcript + timing
emily setup                # interactive first-run wizard (see below)
emily doctor               # health checks (see below), exit code 1 on any failure
emily keys set <ID>        # prompt (hidden input) and store in Keychain
emily keys list            # show every known id (providers + tavily/brave) with source: env / keychain / missing (never print values; masked only with --show-masked)
emily keys remove <ID>
emily models list          # catalog (stt + tts) with installed/missing + size
emily models download [ID]... # default: the configured stt model + configured kokoro model + voicevox (Japanese voice, ~90 MB, where VOICEVOX has a build) + the wake-word model (kws-en, 17 MB)
emily config path|show|edit   # edit opens $EDITOR (fallback `open -t`)
emily memory list|show <ID>|forget <ID>|search <QUERY>|open   # open = reveal memory dir in Finder
emily install-login-item / uninstall-login-item   # LaunchAgent in ~/Library/LaunchAgents/dev.emily.agent.plist
emily icon-set <DIR>       # hidden: writes the app icon as an .iconset folder (used by scripts/bundle.sh)
```
Global flags: `-v/--verbose` (repeatable), `--config <PATH>`.

## Startup (`run`, `listen`)

1. Load config (error → clear message with path and line).
2. Init tracing: file appender `~/Library/Logs/emily/emily.log` (daily rotation, keep 7) + stderr when attached to a TTY. Default filter `emily=info,warn`; `-v` → debug, `-vv` → trace. `RUST_LOG` overrides.
3. Build components **concurrently** where independent: STT load (spawn_blocking; ~1 s for turbo), TTS load, Player, LLM providers (fast, smart, extract), MemoryStore + ConversationLog, ToolRegistry with builtins + MCP servers (MCP connect has a 10 s timeout per server, failures logged and skipped).
4. Warm-up (background, after ready): run STT on 0.5 s of silence once (Metal shader compile happens on first use) and synthesize one short word with TTS, discarding output. This removes first-use latency.
5. Missing API key / model → don't crash: the tray shows "Setup needed" and speaking the hotkey plays the error cue + `say`-based spoken hint ("I need an API key. Run emily setup."). `doctor` and `setup` explain.

## Threads & runtime

- Main thread: tao event loop (required on macOS) owning TrayIcon, Menu, GlobalHotKeyManager.
- A multi-thread tokio runtime (worker_threads = 2 is enough; blocking pool for STT/TTS) runs the Orchestrator.
- Main → orchestrator: `tokio::sync::mpsc::UnboundedSender<Input>`; orchestrator → main: `EventLoopProxy<UiEvent>` (`UiEvent::State(AssistantState)`, `FollowUp`, `Mode`, `Wake(WakeStatus)`, `Level`, `Transcript`, `Reply`, `LastExchange{user, assistant}`, `Notice`, `Quit`).
- `--no-tray` and `listen` skip tao entirely and run on tokio only (`listen` reads stdin lines as toggle).

## Siri-style operation

Emily is meant to live in the menu bar with no terminal. Spec and rationale: `docs/SIRI_MODE.md`.
This section is what the app crate does.

**Modes** (`[assistant] mode`, changed from the tray's Mode menu, which writes the choice back to the
config file; the TOML writer drops comments, which is logged):

| mode | mic | starts a conversation |
|---|---|---|
| `wake` (default) | wake-word detector only | "Hey Emily", tray-icon click, orb click, hotkey |
| `click` | closed until triggered | tray-icon click, orb click, hotkey |
| `off` | closed | nothing (the menu still works); a press shows "Emily is off" |

In wake mode the keyword model (`kws-en`, 17 MB) is downloaded in the background at start-up if it is
missing; the status line says "Setting up wake word…" and Emily works as in click mode until it is
ready (the same fallback applies if the detector cannot start; it is retried every 30 s, so granting
microphone access recovers without a restart). A second `emily run` exits at once (file lock on
`<data dir>/emily.lock`).

**Conversation** (`orchestrator/machine.rs`, still one pure reducer):

```
Idle(standby) ──wake / click / hotkey──▶ Listening ──▶ Finishing ──▶ Transcribing ──▶ Responding(thinking, speaking)
Responding ──job finished──▶ FollowUp  (mic open up to follow_up_secs, waiting for speech to START)
FollowUp ──speech starts──▶ Listening (same capture, same session)      ──timeout──▶ Idle (soft "done" cue)
Responding ──wake word (not Emily's own name)──▶ barge-in: CancelJob, Listening
any ──click orb / tray icon / Cancel──▶ Idle        any ──SetMode(off)──▶ Idle (silent)
```

* New events: `Wake { own_name }`, `FollowUpTimeout`, `Transcribed.text`; new input `SetMode`.
  New actions: `ShowFollowUp`, `ArmFollowUpTimeout`/`DisarmFollowUpTimeout`, `EndSession`, `SetMode`.
  New phase `FollowUp { opened }`. The wake-word detector is not driven by actions: the shell
  derives what it should do from the machine with `machine::wake_desire` (active when standing by,
  thinking, speaking or in the follow-up window; paused while the user is being recorded or
  transcribed; off outside wake mode or when setup is incomplete).
* **Self-name guard**: the shell computes `own_name` from the `PlayGate` (the sentence playing, or one
  that ended less than 1.5 s ago, contains the assistant's name (`agent.name`), the last word of the wake phrase or a spelling the detector accepts for it) and passes it
  in; the reducer ignores such a detection while Responding.
* **End phrases** (`orchestrator/intent.rs`): the transcript is normalised (lower case, punctuation
  and apostrophes removed, a leading "hey emily"/"okay" and a trailing "emily"/"please" ignored) and
  must equal a configured phrase of at most 4 words. "stop the timer" still reaches the model. Thank-you
  variants get "You're welcome." (from the phrase cache); the others only the soft done cue. Either way
  the agent session ends (`EndSession`, memories consolidated) and no LLM call is made.
* **False starts**: a cough in the follow-up window (too little speech, or an empty transcript) is
  ignored once silently; after that, or after a first request that was not understood, Emily
  apologises and listens again; two misses in a row end the conversation.
* Errors, notices and the setup hint never open a follow-up window.

**Overlay** (`app/src/overlay/`): a 400 × 116 pt `wry` web view in a borderless, transparent,
always-on-top, all-Spaces, non-focusable `tao` window at the top right under the menu bar.
`model.rs` (pure) decides what to show and when; `protocol.rs` encodes the frames (JSON, never
spliced into script by hand) and decodes the page's messages (`ready`, `stop`, `start`);
`geometry.rs` places the window and hit-tests the orb; `mod.rs` owns the window. Rust feeds it the
`UiEvent`s (`State`, `FollowUp`, `Transcript`, `Reply`, `Level`, notices) and polls it from the tray's
event loop. The window ignores the mouse except while the pointer is over the orb (a window that
ignores the mouse gets no events, so the pointer is polled at 20 Hz while the overlay is on screen).
It appears when a conversation starts, fades 1.5 s after standby and is destroyed after 60 s hidden.
`assistant.overlay = false` turns it off. The card is translucent but not truly blurred (the web view
cannot blur the desktop behind it).

Mic level: the orchestrator reports `Capture::level()` about 15 times a second while the microphone
is open. Reply sentences are shown when they start playing (the `PlayGate` tells the shell when each
queued sentence begins). Long tools: after 20 s the turn says "Still working on it." (at most once per
30 s, never over other speech) and the overlay shows "Working: <tool>".

## Orchestrator (app/src/orchestrator.rs)

```rust
pub enum Input { HotkeyDown, HotkeyUp, Toggle /* listen-mode Enter, Talk now, tray click */, Cancel /* orb or tray click while active */, ReloadConfig, SetMode(AssistantMode), Shutdown }
```

Owns: Agent, Arc<dyn SpeechToText>, Arc<dyn TextToSpeech>, Player, config, current `Option<Capture>`,
current turn `Option<TurnHandle { cancel: CancellationToken, join: JoinHandle<()> }>`.

State transitions (single task, `tokio::select!` over input channel, capture events, turn completion, idle tick every 30 s):

- **HotkeyDown / Toggle while Idle**: `agent.expire_if_idle()` (if it returns history → spawn consolidation), start Capture, cue ListenStart, state Listening, and fire-and-forget `fast_provider.warm()` (TLS handshake overlaps with the user speaking).
- **HotkeyDown / Toggle while Thinking or Speaking (barge-in)**: cancel turn token, `player.stop()`, await the turn task (it finishes quickly once cancelled), then start listening as above.
- **HotkeyUp in Hold mode while Listening**: finish capture → process utterance.
- **Toggle mode**: second HotkeyDown, `CaptureEvent::SpeechEnded`, or `MaxDurationReached` → finish capture → process. In Hold mode `MaxDurationReached` also finishes. HotkeyUp ignored in Toggle mode.
- **A press shorter than 250 ms in Hold mode** (tap) → treat as Toggle for that turn (hands-free one-off). Document this.
- **Process utterance**: cue ListenStop; if `speech_ms < min_speech_ms` → state Idle, cue Cancelled, done (an accidental tap stays silent). Else state Transcribing: `emily_stt::prepare_audio`, then STT in spawn_blocking with `TranscribeOptions { languages: cfg.stt.languages, vocabulary: cfg.stt.vocabulary + titles of pinned/profile memories (names, projects — capped), previous_text: last user utterance this session, beam_size: cfg.stt.beam_size }`.
  - Empty transcript after real speech (speech_ms ≥ min) or confidence < 0.25 → speak "Sorry, I didn't catch that." (no LLM call), state Idle.
  - Otherwise spawn the **turn task** with `UserTurn { text, stt_confidence: Some(confidence), language }`. Show the transcript immediately in the tray ("You: …") so the user can see misrecognitions, and log it with its confidence.
- **Turn task** (owns its CancellationToken):
  - state Thinking. Create `SentenceChunker`. Spawn **TTS worker**: receives sentences over an mpsc, synthesizes each in spawn_blocking in order, `player.enqueue`; on first enqueue emits state Speaking. Worker exits on channel close or cancel.
  - Run `agent.run_turn(text, events_tx, cancel)`; for each `AgentEvent::TextDelta` → `chunker.push` → sanitize → send non-empty sentences to TTS worker. `ToolStarted{hint: Some(h)}` → if nothing spoken yet this turn, send `h` to TTS worker; state Thinking{tool}. 
  - On completion: `chunker.finish()` → send; close channel; await worker; `player.wait_idle()` (select with cancel); state Idle. UiEvent::LastExchange.
  - On error: log; speak a short, human error ("Sorry, I couldn't reach DeepSeek." / "Your API key was rejected." / "I hit a network error.") — map LlmError variants; cue Error; state Idle.
  - The agent is shared between orchestrator and turn task via `Arc<tokio::sync::Mutex<Agent>>`; only one turn runs at a time.
- **Idle tick**: `expire_if_idle` → background `consolidate` with extract profile (errors logged only).
- **Shutdown**: cancel turn, stop player, end_session → consolidate with a 15 s timeout, then exit.

Latency logging (info): per turn log `speech_ms`, `stt_ms`, `stt_confidence`, `language`, `recording_ended_after_voice_ms`, `first_token_ms`, `first_audio_ms`, `total_ms` (the last three from when the voice really stopped), tool names. This is how we verify "fast".

## Tray (app/src/tray.rs)

- Icon: 22×22 template-style RGBA generated in code: a small filled circle; color/state: Idle = template (monochrome), Listening = red, Transcribing/Thinking = amber, Speaking = green, Error = grey with ! (use `icon_as_template(true)` only for idle).
- Left-click on the icon talks (or ends the conversation in progress); right-click opens the menu. `TrayModel` (pure, tested) decides the status line, icon and checkmarks.
- Menu: status line (disabled: `Listening for “Hey Emily”`, `Setting up wake word…`, `Emily is off`, the state while active, notices), "Talk now (⌥Space)" (becomes "Stop" while active), **Mode ▸** (radio-style checkmarks: Wake word (“Hey Emily”) / Click or hotkey only / Off), separator, `Last: “…”` (disabled, 60 chars), separator, "Open Workspace", "Open Memory", "Edit Config", "Reload Config", "Start at Login" (checked when the LaunchAgent file exists; toggling only writes or removes the file, it never loads or unloads it), separator, "Quit Emily".
- Icons: dot (idle), ring (off), red dot (listening and follow-up), amber ring (busy), green ring (speaking), grey ! (error).
- Hotkey: parse `config.hotkey.key` with global-hotkey's `HotKey::from_str`; on failure fall back to Alt+Space with a warn and a notification in the status line.

## setup wizard

Plain terminal prompts (stdin), no TUI crate:
1. Choose fast provider (numbered list of builtins; default deepseek) → model (suggested default per provider: deepseek→deepseek-flash, anthropic→claude-haiku-5-5, openai→gpt-5-mini, gemini→gemini-flash-latest, groq→openai/gpt-oss-120b, openrouter→openrouter/free, meta→muse-spark-1.3, ollama→qwen3:8b) → key (hidden) unless ollama/present.
2. Choose smart provider/model (default same provider; deepseek→deepseek-v4-pro).
3. Optional web search key (tavily/brave) → sets tools.web_search.
4. Home location (for weather) and language (`auto`/`en`/…).
5. Write config (preserving an existing file: load → modify → save, after confirming overwrite), download models with progress bars (indicatif), run a quick `doctor`.

## doctor

Checks, each printed `✓`/`✗` with a fix hint: config parses; fast/smart/extract providers have keys; a 1-token test request to the fast profile (latency printed); STT model present (size check); TTS model present (if kokoro); microphone: open capture for 300 ms and verify non-zero signal (hint about Privacy settings); output device opens; MCP servers connect; workspace writable; memory dir writable; `say` available.

## Packaging (scripts/)

- `scripts/bundle.sh [--skip-build] [--out DIR]`: `cargo build --release -p emily -p emily-pdf-helper`, create `dist/Emily.app/Contents/{MacOS,Resources}`, Info.plist (CFBundleIdentifier `dev.emily.agent`, LSUIElement true, NSMicrophoneUsageDescription "Emily listens for “Hey Emily” and to your requests. Audio stays on this Mac.", LSMinimumSystemVersion 13.0), copy the binary (everything is statically linked) and `emily-pdf-helper` (prints `make_pdf` with the WebKit of macOS; found next to `emily`), draw the icon (`emily icon-set` + `iconutil` → `Emily.icns`), sign both executables and the bundle. Identity: `$EMILY_SIGN_ID` (`-` = ad-hoc), else the first "Apple Development" identity, else ad-hoc (same logic as `install-dev.sh`; a stable identity keeps the microphone permission across rebuilds). The bundle's binary with no arguments behaves like `emily run`.
- `make_pdf` (PDF engine): on the Mac it prints with `emily-pdf-helper` (WebKit); only `EMILY_PDF_ENGINE=chromium` uses Chrome/Edge/Brave/Chromium. The helper is found by `EMILY_PDF_HELPER`, else next to `emily` (a development build also looks in its `target/<profile>` folder). The helper is signed with the hardened runtime and no entitlements. Both engines now get a `<!doctype html>` added when the document has none, so the Chromium path also lays out in standards mode (before, a document without a doctype was laid out in quirks mode). `<link>` tags for `preconnect`, `dns-prefetch`, `prefetch`, `preload` and `prerender` are removed before printing.
- `emily install` copies the bundle with `ditto` to `/Applications` (or `~/Applications` if that is not writable), then writes the LaunchAgent for the *bundle's* binary and loads it (which starts it). The tray's "Start at Login" only writes/removes the plist.
- `install-login-item` writes a LaunchAgent that runs the bundle you are running from, else an installed bundle, else the current exe; `KeepAlive` false, `RunAtLoad` true; then `launchctl bootstrap gui/$UID <plist>`.

## Japanese voice (VOICEVOX)

Japanese is spoken by [VOICEVOX](https://voicevox.hiroshiba.jp/) (neural, runs locally, free for personal use) instead of the robotic macOS voice. The default is `[tts.voices] ja = "voicevox:No.7/アナウンス"` (speaker No.7, announcer style).

- **Install:** `emily models download voicevox` (about 90 MB: VOICEVOX core 0.17.1, its onnxruntime 1.17.3, the Open JTalk dictionary and the No.7 voice) into `<models dir>/voicevox/{lib,dict,voices}`. The licence and terms texts are kept next to the files. Available on macOS (Apple Silicon and Intel), Windows x64 and Linux x64/arm64. About 200 MB of memory while loaded; it is unloaded after `assistant.idle_unload_secs`.
- **Credit (required by the voice terms):** wherever the voice is heard or shown, credit it as "VOICEVOX:No.7" (`VoicevoxEngine::credit()` returns the text for the speaker in use).
- **Not installed?** Japanese falls back to `system:Kyoko` (one warning in the log per failure pause), so nothing breaks.
- **Other voices:** `ja = "voicevox:冥鳴ひまり"` (the speaker's ノーマル style), `ja = "voicevox:No.7/読み聞かせ"`, or a numeric style id `ja = "voicevox:30"`. Only the voice model that has the style is loaded; extra `.vvm` voice files can be put in `voices/`. Back to the old voice: `ja = "system:Kyoko"`.
- **Kanji without kana:** `[tts] kanji_language = "ja"` (default) sends kanji-only text, such as "The word 日本 means Japan", to the `ja` voice; set `"zh"` to send it to the `zh` voice. Sentences with kana are always Japanese.
- **Japanese speed:** `[tts] japanese_speed = 1.0` (0.5–1.5) sets how fast the VOICEVOX voice speaks, separately from `speed`, so a fast English voice does not rush a learner's Japanese.
- **Hardened builds:** `scripts/bundle.sh` signs Developer-ID builds with `scripts/entitlements.plist` (`disable-library-validation`) so the hardened runtime can load the downloaded VOICEVOX libraries.
- **For plugins:** `emily_tts::voicevox::shared(models_dir, style)` gives the one shared engine, which also offers `analyze` (reading and pitch accent of any text) and `synthesize_phrases` (say a word with an exact accent).

## Japanese tutor (plugin `japanese`, `plugins/japanese`)

A tutor for a complete beginner. Emily talks English; every Japanese word is written in Japanese script so the VOICEVOX voice says it. Part 1 has no pronunciation scoring: the model leads the lesson from what you say, the plugin supplies the content, cards, progress and listening.

- **Start:** say "let's practise Japanese" (or "practise kana", "practise phrases"). Say "stop" to end. The tool is called `japanese` (`start`, `stop`, `show`, `lookup`, `result`); `emily plugins` lists it.
- **While practising:** Emily listens for English and Japanese and waits longer before she decides you are done (`pause_ms`). A note such as `Japanese practice on (words). Today: 3 done, 2 correct; weak: きって.` goes to the model with each message.
- **Content:** the Nihongo Path pack (`plugins/japanese/content/pack.json`, N5 then N4 vocabulary, grammar, kana), embedded and parsed on first use.
- **Progress:** `<data dir>/plugins/japanese/progress.json`, one Leitner box per word (due again after 0, 1, 2, 4, 7, 15, 30 days). A wrong answer goes back to box 1. A corrupt file is kept as `progress.json.bak` and practice starts fresh.
- **Config** (`[plugins.japanese]`): `enabled` (default true), `voice` (default `"No.7/アナウンス"`, used for the reading and pitch), `new_per_day` (default 5, 1 to 20), `pause_ms` (default 1200, 500 to 4000). Unknown keys and values out of range are errors that name the plugin.
- **Voice and pitch:** `emily models download voicevox` gives the voice and the pitch accent on the card (high moras in the accent colour, credit "VOICEVOX:No.7" in the footer). Without it the tutor still works: readings come from the pack, there is no pitch, and Japanese is spoken by Kyoko.
- **Tests:** `cargo test -p emily-japanese`. One ignored test needs the Phase 0 VOICEVOX download: `cargo test -p emily-japanese --release -- --ignored --nocapture`.
