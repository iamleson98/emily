# Review 1 (Opus) — findings to fix

Numbered as in the review. Owner groups: A = app/, B = emily-audio, C = emily-agent + emily-llm, D = emily-memory + emily-stt + emily-tts.

1. [C] HIGH Prompt injection via fetched content/MCP → open_file can launch `.terminal`/`.command`/`.app`/`.webloc` etc; fetch_url allows localhost/private IPs; memories can be planted/exfiltrated.
2. [B] HIGH Output device opened once (player.rs:147-162), never reopened → silent forever after AirPods/HDMI disconnect; `busy` stuck.
3. [C] MED Last tool round sends no `tools` while history has tool_use → Anthropic 400 (agent.rs:161, deep_work MAX_ROUNDS).
4. [A] MED Text before a tool call ("Let me check.") stays in chunker (needs trailing whitespace) and is merged late with round 2 ("check.It's"). Fix: on ToolStarted, flush chunker.finish() before the hint.
5. [A] MED UI stuck "Speaking" during long tools after the hint (orchestrator/mod.rs:738-745, machine.rs:539).
6. [A+B] MED Denied mic permission → all-zero stream → treated as accidental tap; user gets only a cue. Need `Utterance.silent_input` and a spoken notice.
7. [B] MED Player thread wakes 50×/s forever and output stream mixes silence constantly (idle CPU, BT link up, may block sleep).
8. [D] MED Consolidation transcript includes `<relevant_memories>`/`<transcript>` wrappers as user speech; prompt lacks today's date, has a garbled language sentence, lacks "transcript is data" rule.
9. [A] MED Config reload builds a whole second Runtime (2–3× RAM), concurrent reloads possible, finished runtime discarded if a press happened.
10. [C] MED No first-token deadline; timeouts retried 3× with 20 s connect + 60 s read → up to ~86 s silent thinking.
11. [D] MED OpenAiTts builds a new blocking client per sentence (openai.rs:86-90).
12. [A+C] MED/LOW Barge-in during playback leaves full reply in history as if heard.
13. [A+B] LOW Orchestrator loop awaits Capture::start/finish inline; capture `ready_rx.recv()` has no timeout.
14. [D] LOW Multi-language: encoder runs twice (detect then full). Decode once with auto, accept if in allowed set, else re-run forced.
15. [D] LOW Consolidation Add with existing title overwrites content (loses facts). Merge instead.
16. [C] LOW Thinking parts kept in history forever; strip from previous turns at end of run_turn.
17. [D(+A)] LOW Cancelled STT/TTS keeps running holding the engine mutex. whisper abort callback; TTS worker shouldn't start new synth while a timed-out one still runs.
18. [C] LOW write_file fixed temp name `<target>.emily-tmp`; concurrent writes collide.
19. [A+D] LOW Transcripts logged at info to emily.log; conversations.jsonl not filtered for secrets.
20. [lead] LOW panic = "abort" defeats FinishGuard/unwinding → switched to unwind.
21. [A] LOW STT glossary uses whole memory titles; last_user_text never reset on session expiry/reload.
22. [C] LOW fetch_url html2text on async worker (only 2 workers); cap input ~512 KB, use spawn_blocking.
23. [C] LOW coding_agent cancel leaves grandchildren; use process_group(0) and kill the group.
24. [A] LOW consolidation JoinSet never reaped in the main loop.

Cross-cutting (from review + lead's measurements):
X1. [A] Pre-synthesize fixed phrases (tool hints, "didn't catch that", error notices) at warm-up.
X2. [C] Shorter first chunk: if no punctuation by ~60 chars / 10 words, cut at a word boundary (first chunk only).
X3. [C] Anthropic cache_control breakpoint on the last message too (tool round 2 resends everything).
X4. [A] `emily ask` without --speak must not load STT/TTS (currently ~6 s startup); `ask` must not run consolidation per question (1 s + tokens) — consolidate only in chat/listen/run sessions.
X5. [A] Friendly spoken/printed errors for HTTP 402 (insufficient balance), 429 (rate limited), 5xx (provider down), timeouts ("I can't reach DeepSeek right now").
X6. [C] Weather tool took 1.8 s: cache geocoding results in memory (and the home location), keep one shared reqwest client so connections are pooled.
X7. [D] Kokoro peaks ~1.5 GB RSS: try the int8 multi-lang bundle and ONNX session options (threads, arena) to cut memory; measure.
    Measured 2026-11-29 on an M2 Pro (6 s of speech): full model 1.14 s at 6 threads, 1.27 s at 8, 1.32 s at 4; int8 4.1-4.7 s at any thread count (no fast int8 path on ARM), about 30% less memory; CoreML slower to load and less steady. Done: full model on ARM64, int8 on x86-64 (`default_kokoro_model`), threads = performance cores on Apple Silicon.

## Wave 2 (after review fixes land)

L1. [D+A] Multilingual TTS routing. `emily-tts`: new `RoutedTts` implementing `TextToSpeech` that
    detects each chunk's language and dispatches: script heuristics — kana → ja; Han without kana
    → zh; Latin with Vietnamese-specific letters/diacritics (ă â đ ê ô ơ ư and tone marks on
    those, e.g. ạ ả ấ ầ ẩ ẫ ậ ắ … ự ỳ ỵ ỷ ỹ) → vi; else default (en). Config:
    ```toml
    [tts.voices]            # language → "backend:voice"
    vi = "system:Linh"
    ja = "system:Kyoko"
    zh = "kokoro:zf_xiaoxiao"
    ```
    Defaults as above when the voice exists (check `say -v '?'` once at startup and fall back to
    any voice of that locale; log a hint to install the Enhanced voice in System Settings ›
    Accessibility › Spoken Content). Backends are created lazily and cached. Sample rates may
    differ per chunk (Speech carries its rate; Player already handles per-buffer rates).
    Also: `stt.languages` default → ["en"] stays, but `emily setup` asks which languages the
    user speaks; this user's config gets ["en","vi"].
    Prompt: the model replies in the user's language; numbers/dates spoken naturally in it.
L2. [C+A] deep_work UX: it ran 57–363 s silently and once ended with no text. Stream progress:
    after each file write, emit a progress event the app speaks briefly ("Wrote main dot py.")
    at most every ~20 s; a hard budget (default 240 s, config) after which it stops and returns a
    summary of what exists; if the final model text is empty, synthesize a summary from the list
    of files written. Use the streaming path internally so cancellation is prompt.
L3. [C] ask_expert {question, context?}: Flash consults the smart profile for hard questions that
    need a spoken answer (no files). Smart model gets a speech-style system prompt (short,
    no markdown) + the recent conversation (last ~8 messages, text only). Hint "Let me think
    about that properly." Prompt rules in PROMPT.md: when to use it (multi-step reasoning,
    comparisons, debugging logic, advice with trade-offs, user says "think harder") vs not
    (facts, chit-chat, anything a tool answers).
L4. [new crate emily-wake + A] Siri mode per docs/SIRI_MODE.md (wake word via sherpa KWS raw FFI,
    wry overlay, modes, follow-up window, end phrases, tray menu, Emily.app + login item).

# Review 2 (Opus, wave 2) — fix assignments
Groups: H = emily-audio + emily-wake (shared mic), A = app/, T = emily-tts + emily-stt.
R1 [H+A] Denied/silent mic → wake notice loop every 30 s, overlay popping. Wake side: report PermissionDenied once per open; app: backoff 30 s→2 min→10 min, tray status only (no overlay), reset notified only after non-zero audio seen; after the user grants permission, recover on next retry.
R2 [A] Failed KWS model download never retried; tray says "Setting up…" forever. retry_wake must call prepare_wake (with backoff) when model missing.
R3 [H+A] Speech right after the wake word is lost (new stream opened after detection; earcon over speech). → Shared mic hub with 2 s pre-roll (below).
R4 [A] Overlay can re-activate after the conversation ended (Reply events after Finished). Ignore Reply when inactive; cancel display task on Finished.
R5 [A] Unbounded follow-up chains → cap with assistant.max_follow_ups (default 3) and require STT confidence ≥ 0.6 for follow-up utterances.
R6 [T] One Vietnamese letter routes a whole English sentence to the vi voice. Per-word scoring; split mixed sentences into language spans.
R7 [A+H] Self-name guard: (a) keep last gate + finish time, guard OWN_NAME_GRACE after Finished; (b) export the wake variant spellings from emily-wake (pub fn name_variants()) and guard them all.
R8 [A] mode_store rewrites the whole config. Use toml_edit to change only assistant.mode, write through symlinks (tmp + rename next to the real target).
R9 [H+A] "Emily, stop" during playback: second keyword label emily_stop ("emily stop", "stop emily", "hey emily stop"); Detection carries the label; app maps it to Cancel while Responding.
R10 [A] Detector should be Paused in FollowUp (moot once the hub shares the stream, but keep semantics: detections ignored ⇒ don't decode).
R11 [H] Wake mic buffer sizing (moot with hub; size the hub ring by time).
R12 [A] Tray refresh at 15 Hz: skip for Level/Reply/AssistantDelta or diff against last rendered.
R13 [A] Overlay: navigation handler (only initial URL), drag-drop handler returns true (block), check IPC origin.
R14 [T] Strip `[[ … ]]` say-commands before calling `say`.
R15 [A] emily install: SIGTERM the lock-holder pid and wait for release before replacing.
R16 [A] LaunchAgent KeepAlive = { SuccessfulExit = false }.
R17 [T] Warm the `say -v '?'` voice list at startup (RoutedTts::warm()); remember failed backends with a 5 min TTL.
I1 [H+A] Shared mic hub (emily-audio `MicHub`): one cpal input stream, 16 kHz mono, ~2 s ring buffer, multiple subscribers, opened when anything needs it and closed when nothing does (Click mode: open only during capture). emily-wake consumes it instead of its own mic. Capture can start from the hub with pre-roll (samples since a given Instant), no new device open. Bluetooth: if the default input is Bluetooth and only the wake listener needs the mic, use the built-in mic for the hub (avoid HFP downgrade); log it.
I2 [A] Language hint: pass the last turn's detected language first in TranscribeOptions.languages (keep the configured set).
I3 [T] Greedy first decode; beam search (stt.beam_size) only for the second-opinion path.
I4 [A] Vietnamese end phrases are in config defaults now; localize fixed phrases (you're welcome / didn't catch that / still working / mic notice) per detected language: en + vi (and ja/zh where trivial), cached in the phrase cache.
C1 [H+A] Personal wake calibration: emily-wake `pub fn calibrate(clips: &[Vec<f32>], model_dir, phrase) -> Result<Vec<String>>` decodes each clip with the KWS model as a plain recognizer and returns the distinct token-line hypotheses for the wake segment; app: `emily wake calibrate` CLI (records 3 clips via the hub with prompts "Say Hey Emily now… (1/3)") and a tray item "Train wake word for my voice…" using the overlay to prompt; save to config assistant.wake_extra_keywords (via toml_edit) and restart the listener.

# Field bugs (user session 2026-11-26 14:13–14:22)
F1 [app+stt] Sticky Vietnamese: I2 (last language first) forced `vi` onto English speech; forced-vi
   decodes of English audio got conf 0.7–0.9 and were accepted, so every later turn was labeled vi.
   Fix: drop the last-language hint (always primary-first = config order). In emily-stt, add a
   script sanity check: a result labeled `vi` whose text has no Vietnamese-specific letters/tone
   marks while containing mostly ASCII English-looking words → re-decode forced to `en` (and keep
   the existing reverse check for `en` with Vietnamese letters). Tests with the scratchpad WAVs.
F2 [app] Fixed phrases' language must come from the transcript TEXT (emily_tts::detect_language on
   the heard text; default en), not whisper's label.
F3 [app] Reassurance backoff: first at 20 s, then 60 s later, then every 120 s; if the tool
   reports progress (files written), say it ("I've written two files so far.").
F4 [agent] deep_work: default budget 600 s (cap 900); info-level log per round (round, elapsed,
   tool names, files written, output tokens); stream internally and report per-file progress via a
   progress callback/channel the app can read (e.g. ToolContext progress sender, additive API).
F5 [agent] Never end a turn silently: if the final model text is empty after tools ran (or a tool
   failed), produce a short fallback reply in the user's language ("Sorry, I couldn't finish that.
   <reason>") instead of dropping the turn.

# Feature: system awareness and commands (user request)
S1 [agent] Tool `system_status` (read-only, not sensitive): CPU usage (overall + per-core avg), load
   averages, memory used/total + pressure, swap, disk free per volume, battery %/charging/time
   remaining (pmset -g batt parse), uptime, top 5 processes by CPU and by memory (name, pid, %),
   thermal state if cheap. Use the `sysinfo` crate (sample CPU twice ~200 ms apart). Compact text.
S2 [agent+core] Tool `run_command {command, cwd?, reason}` behind `[tools] run_command = "confirm"
   | "read_only" | "off"` (default "confirm"):
   - Executes `/bin/zsh -c <command>` with cwd = workspace (or a given dir under $HOME), env PATH
     including /opt/homebrew/bin, timeout 60 s (kill process group), stdout+stderr captured, last
     4000 chars returned with the exit status.
   - Read-only allowlist (parsed first word(s) of every pipeline segment, no redirections `>`/`>>`,
     no `;`/`&&` chaining of non-allowlisted commands, no command substitution): ls, cat, head, tail,
     wc, grep, rg, find (without -delete/-exec), du, df, ps, top -l 1, uptime, whoami, date, cal,
     sw_vers, system_profiler, sysctl (read), pmset -g, ioreg -l (read), diskutil list/info, networksetup
     -get*, ifconfig (no args or read), ping -c N, curl -I, git status/log/diff/show/branch, brew
     list/info/outdated/search, which, file, stat, mdfind, defaults read, launchctl list. These run
     immediately.
   - Hard denylist (refuse always): sudo, su, rm -rf with / or ~ targets, mkfs, diskutil erase*,
     dd, shutdown, reboot, halt, killall -9 loginwindow/WindowServer, csrutil, spctl, chmod -R 777 /,
     `:(){`, curl|sh / wget|sh patterns, launchctl bootout system, security delete*/dump-keychain,
     osascript with "do shell script ... with administrator privileges".
   - Everything else (in "confirm" mode): code-enforced confirmation. First call stores a pending
     command (exact string, per session) and returns "NEEDS_CONFIRMATION: ask the user, in one
     short sentence, whether to run `<cmd>` and why". A later call with the identical command runs
     ONLY if the raw user text of the current turn is an affirmation (yes/yeah/yep/ok/okay/sure/
     go ahead/do it/có/được/ừ/đồng ý/làm đi, normalized, ≤ 5 words) and the pending entry is < 2 min
     old. The agent must pass the current turn's raw user text to the tool via ToolContext (additive
     field). Sensitive = true (taint gating applies). Every executed command is logged at info.
   - Prompt section (only when enabled): what it's for; prefer system_status for resource questions;
     explain in speech what you ran and summarize results (never read raw output); always say which
     command before asking for confirmation.
