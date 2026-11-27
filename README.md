# Emily

A voice assistant for macOS that lives in your menu bar. Say **"Hey Emily"** (or click the
icon), talk naturally, and hear the answer. Speech recognition, the wake word and the voice all
run **locally on your Mac**; only the text of your request goes to the AI provider you choose.

- **Fast:** about 2–3 s from the end of your sentence to the start of the answer. It speaks
  the first sentence while the model is still writing the rest.
- **Light:** a single 30 MB Rust binary; ~3% of one CPU core while waiting for "Hey Emily".
- **Smart:** a fast model chats with you and hands hard questions to a stronger one
  (`ask_expert`) and code or documents to it (`deep_work`, which writes files to `~/Documents/Emily`; an existing `~/Documents/Javis` keeps being used until you create the new folder).
- **Remembers you:** long-term memory in plain markdown files you can read and edit, with fast local search (a rebuildable SQLite index next to them), short summaries of past conversations, and a weekly tidy that merges duplicates and retires stale notes.
- **English:** speech recognition, the voice and Emily's own phrases are English. Other
  languages for recognition are configurable.
- **Your providers:** DeepSeek (default), OpenRouter (including free models), Anthropic, OpenAI,
  Gemini, Groq, Meta (Muse Spark), xAI, Mistral, Ollama, or any OpenAI-compatible server.

## Quick start

```bash
./scripts/bundle.sh          # builds dist/Emily.app
javis install                # copies it to Applications and starts it at login
javis keys set deepseek      # paste your API key (stored in the macOS Keychain)
javis models download        # speech, voice and wake-word models (~950 MB, once)
```

Then open **Emily** from Applications (or log out and in). A dot appears in the menu bar.

> The first time, macOS asks for microphone access and, when Emily first reads your API key,
> for your password: choose **Always Allow**. Emily is signed with a stable identity, so this
> doesn't come back after updates.

## Talking to Emily

| To… | Do this |
|---|---|
| Start | Say **"Hey Emily"**, click the menu-bar icon, or hold **⌥ Space** |
| Follow up | Just keep talking within ~6 s after it answers. No wake word needed |
| Interrupt | Say **"Emily, stop"** or "Hey Emily" while it speaks, click the orb, or press ⌥ Space |
| Finish | Say **"stop"**, **"thanks"**, **"that's all"**, click the orb, or stay quiet |
| Wake word misses you? | Menu bar → **Train Wake Word for My Voice…** (or `javis wake calibrate`): say "Hey Emily" 3 times |
| Pause listening | Menu bar → Mode → **Click / hotkey only** or **Off** (the mic fully closes) |

The floating orb in the top-right corner shows what Emily **heard**. If it misheard you, you'll
see it immediately. Low-confidence transcripts get a small "?" and Emily double-checks before
doing anything costly.

Examples: *"What's the weather today?"* · *"How is Nvidia's stock doing?"* · *"Remember that
my sister's name is Lan."* · *"Think harder: should I rent or buy?"* · *"Write a Python script
that renames my photos by date."*

## Configuration

`~/.config/javis/config.toml` (open it from the menu: **Edit Config**, then **Reload Config**).
Everything has a sensible default; only set what you want to change.

```toml
[llm]
fast_profile = "fast"          # deepseek-flash: conversation
smart_profile = "smart"        # deepseek-v4-pro: ask_expert / deep_work

# Built-in profiles: fast = deepseek-flash, max_tokens 1024, reasoning_effort "none" (no thinking
# phase, so the first word arrives quickly); smart = deepseek-v4-pro, max_tokens 64000,
# reasoning_effort "high". reasoning_effort is none | low | high | max, sent to OpenAI-compatible
# servers only (thinking tokens count toward max_tokens); leave it out for the provider default.
[llm.profiles.smart]
provider = "deepseek"
model = "deepseek-v4-pro"
max_tokens = 64000
reasoning_effort = "high"

[llm.profiles.free_fast]       # example: a free model on OpenRouter
provider = "openrouter"
model = "google/gemma-4-31b-it:free"

[stt]
languages = ["en"]             # one entry forces that language; several restrict auto-detection
vocabulary = ["Nvidia", "Saigon"]

[tts.voices]                   # voices for other languages: "kokoro:<voice>", "system:<macOS voice>", "openai:<voice>"
ja = "system:Kyoko"

[assistant]
mode = "wake"                  # wake | click | off
wake_sensitivity = 0.5         # higher = wakes more easily
follow_up_secs = 8             # how long Emily keeps listening after a reply
# max_follow_ups = 0           # 0 = a conversation lasts as long as you keep talking
idle_unload_secs = 300         # unload the speech models after this long without a conversation (0 = never); idle memory ~150 MB instead of ~1.9 GB

[agent]
# name = "Emily"               # what the assistant calls itself (system prompt, menu, notifications);
                               # keep wake_phrase in step: "hey <name>"
home_location = "Hanoi"
```

For better system voices, download the **Enhanced** versions in System Settings →
Accessibility → Spoken Content → System Voice → Manage Voices.

Optional keys: `javis keys set finnhub` (free, for reliable stock prices), `javis keys set
tavily` or `brave` (web search), then set `[tools] web_search = "tavily"`.

## Commands

```
javis run            menu-bar app (what Emily.app runs)
javis listen         voice mode in the terminal (press Enter to talk), handy for debugging
javis chat | ask     text mode through the same agent
javis doctor         check keys, models, microphone, provider latency
javis setup          interactive first-run wizard
javis keys …         set / list / remove API keys (Keychain)
javis models …       list / download models
javis memory …       list / show / search / forget / tidy (`--dry-run`) memories, or open the folder
javis wake calibrate teach the wake word your pronunciation (3 takes, ~10 s)
javis install        copy Emily.app to Applications and start it at login
javis say | transcribe   test the voice or speech recognition
javis eval …         record your own voice and measure recognition on it
```

## Measuring with your voice

Change speech settings (model, languages, vocabulary, silence timing) on data, not on a hunch.
Record about 30 sentences once, then re-run the same recordings after every change. Everything
is local: the eval loads only the speech model, and never touches the Keychain or an API key.

```
javis eval record                  # read 30 English prompts; Enter starts, Enter (or 3 s of quiet) stops
javis eval record --prompts my.txt # add your own prompts, one per line
javis eval run --json              # score every recording, and save results/<time>.json
# ...change ~/.config/javis/config.toml (stt.model, stt.languages, stt.vocabulary, audio.end_silence_ms)...
javis eval run --json
javis eval compare A.json B.json   # what got better, what got worse
```

While recording: Enter records, `s` skips, `q` quits, `r` after a take records it again.
Takes are kept whole, with your natural pauses and at least 1.5 s of real silence at the end
(Enter stops, or 3 s of silence does), so they can be replayed through turn-taking timing.
Quitting is safe: run the same command to resume where you stopped (`--redo` offers recorded
prompts again; `--set NAME` keeps separate sets). Recordings are saved as 16 kHz mono WAV with a
`manifest.json` in `~/Library/Application Support/javis/evals/<set>/`. This is your voice, so
it stays outside the repo.

`eval run` transcribes with the configured model, languages, vocabulary and second-opinion
logic, as the live app does (only the previous-utterance context is omitted). Per item and in
total it reports word error rate (lower-cased, punctuation stripped), the detected language,
confidence, recognition time, and the simulated end-of-turn delay, plus the five worst items. The
end-of-turn column replays each recording through the voice-activity endpointing without
sleeping (`javis_audio::replay_endpointing`): it is the wait after your last word, and
`!cut` marks a recording where a mid-sentence pause was longer than `audio.end_silence_ms`.

## Privacy

- Audio never leaves your Mac. Wake word, recognition and voice are all local.
- Only the transcribed text (plus relevant memories) is sent to your LLM provider.
- API keys live in the macOS Keychain, never in files or logs.
- Web pages and tool results are treated as untrusted. Instructions inside them are ignored, and
  file writes or memory changes need your confirmation in a later turn.
- Memories: `~/Library/Application Support/javis/memory/` (one markdown file each; the `.javis-index.sqlite` beside them is a cache you can delete). Memory search runs on your Mac; only the few memories relevant to what you said are sent to your LLM provider. The conversation log is trimmed to 90 days (`[memory] log_retention_days`).
  Logs: `~/Library/Logs/javis/`.

## Development

Rust workspace: `crates/javis-{core,audio,stt,tts,llm,memory,agent,wake}` plus `app/`.
See `docs/ARCHITECTURE.md` (design), `docs/CONTRACTS.md` (module APIs), `docs/APP.md`,
`docs/SIRI_MODE.md`, `docs/PROMPT.md`.

```bash
cargo test --release --workspace
./scripts/install-dev.sh      # build, sign with a stable identity, install to ~/.local/bin
```

## Renamed from Javis

The assistant is now called **Emily** (the voice is female). What changed and what did not:

- **Wake word**: "Hey Emily" (stop: "Emily stop"). A config that sets `wake_phrase = "hey javis"`
  explicitly keeps working; only the default changed.
- **Learned wake keywords** (`assistant.wake_extra_keywords`) are tied to the phrase they were
  trained for. Lines trained for "Hey Javis" are ignored under "Hey Emily" (a warning in the log
  says so): run `javis wake calibrate` (or *Train Wake Word for My Voice…*) again. New lines are
  saved with an `@hey_emily` tag; untagged lines from older versions are kept only if their
  letters are close to the current phrase.
- **Unchanged on purpose**: the `javis` command, the Keychain service `javis`, `~/.config/javis`,
  `~/Library/Application Support/javis`, the logs folder, the `JAVIS_*` variables and the bundle
  identifier `dev.javis.agent` (so the microphone permission and Keychain "Always Allow" carry over).
- **Upgrading**: `scripts/bundle.sh` then `javis install` installs `Emily.app`, removes
  `/Applications/Javis.app` and points the login item (same LaunchAgent label) at the new app.
