# Emily

A voice assistant for macOS that lives in your menu bar. Say **"Hey Emily"** (or click the
icon), talk naturally, and hear the answer. Speech recognition, the wake word and the voice all
run **locally on your Mac**; only the text of your request goes to the AI provider you choose.

- **Fast:** about 2–3 s from the end of your sentence to the start of the answer. It speaks
  the first sentence while the model is still writing the rest.
- **Light:** a single 30 MB Rust binary; ~3% of one CPU core while waiting for "Hey Emily".
- **Smart:** a fast model chats with you and hands hard questions to a stronger one
  (`ask_expert`) and code or documents to it (`deep_work`, which writes files to `~/Documents/Emily`; an existing `~/Documents/Emily` keeps being used until you create the new folder).
- **Remembers you:** long-term memory in plain markdown files you can read and edit, with fast local search (a rebuildable SQLite index next to them), short summaries of past conversations, and a weekly tidy that merges duplicates and retires stale notes.
- **English:** speech recognition, the voice and Emily's own phrases are English. Other
  languages for recognition are configurable.
- **Your providers:** DeepSeek (default), OpenRouter (including free models), Anthropic, OpenAI,
  Gemini, Groq, Meta (Muse Spark), xAI, Mistral, Ollama, or any OpenAI-compatible server.

## Install

Download the file for your computer from the [latest release](https://github.com/iamleson98/emily/releases/latest).

**Mac** (macOS 13 or newer): get `Emily-<version>-macos-arm64.dmg` for Apple Silicon (M1 and
later) or `-x86_64.dmg` for an Intel Mac. Open it and drag **Emily** onto **Applications**.
The first time, macOS says it could not verify the app (it is not signed yet). Click
**Done** — not "Move to Trash". Then open **System Settings → Privacy & Security**, scroll to
**Security**, click **Open Anyway** next to "Emily" was blocked, enter your password and click
**Open**. You do this once per version. Or, in Terminal:
`xattr -dr com.apple.quarantine /Applications/Emily.app && open /Applications/Emily.app`.
(On macOS 15 and newer, right-click → Open no longer skips this check.)

**Windows** (10 or 11, 64-bit): run `Emily-<version>-windows-x64-setup.exe`. It installs for
your user only and asks for no administrator rights. If Windows SmartScreen says "Windows
protected your PC" (the installer is not signed yet), click **More info**, then **Run anyway**.
Leave "Start Emily when I sign in" ticked if you want her always there.

Then Emily opens a **setup window** by herself: it helps you choose your AI provider, paste
your key and download the speech models (about 950 MB, once). A dot (Mac) or icon (Windows
notification area) shows she is listening; say "Hey Emily".

To uninstall on a Mac, drag Emily out of Applications. On Windows use Settings > Apps; the
uninstaller asks whether to keep your settings and memories (it keeps them by default).

Each release lists `SHA256SUMS` so you can check your download.

## Build from source

### Quick start

```bash
./scripts/bundle.sh          # builds dist/Emily.app
emily install                # copies it to Applications and starts it at login
emily keys set deepseek      # paste your API key (stored in the macOS Keychain)
emily models download        # speech, voice and wake-word models (~950 MB, once)
```

Then open **Emily** from Applications (or log out and in). A dot appears in the menu bar. If the key
or the models are missing, the **Setup** window opens and does those two steps for you (see
[Setup and Settings](#setup-and-settings)).

> The first time, macOS asks for microphone access and, when Emily first reads your API key,
> for your password: choose **Always Allow**. Emily is signed with a stable identity, so this
> doesn't come back after updates.

## Setup and Settings

You do not need a terminal or a text editor to set Emily up.

**Setup** opens by itself the first time you start Emily (and again whenever the key or a
download is missing). You can also open it any time from the menu: **Setup...**. It walks you
through:

1. **Your key.** Paste a DeepSeek key (the **Get a key** button opens their page). Emily checks it
   with one tiny request and keeps it in the Keychain (Windows: Credential Manager). It never
   shows the key again.
2. **Downloads.** One button downloads the speech models (with sizes and progress). If a download
   fails, press **Try again**. Models you already have are skipped.
3. **Microphone.** Pick a microphone and watch the level bar while you talk.
4. **Hey Emily.** Try the wake word. If she does not hear you well, **Train for my voice**.
5. **Your voice** (optional). Read six sentences so Emily ignores other voices. Skip it and she
   listens to everyone.
6. **Microsoft account** (Windows, optional). Type your Application (client) ID and sign in.
7. **Start at login**, then a few tips.

Every optional step has a **Skip** button. If you close the window, Setup carries on where you
stopped. **Not now** on the first page stops it from opening by itself.

**Settings** (menu: **Settings...**) has the everyday options in plain words: her name, your home
town, the workspace folder (with a folder chooser), how she listens and the shortcut, her voice and
speed, the microphone, "only my voice", which tools she may use (and the terminal mode), the AI
model for talking and for hard jobs (with a button for each key), start at login, and **Open config
file**. **Save** writes `config.toml` and applies it at once.

Saving only changes the lines you changed. Your comments, the order of the file and settings that
the window does not show (MCP servers, token limits, prices) stay exactly as you wrote them. If the
result would not be a valid config, nothing is written and the window says why.

The terminal `emily setup` still works too.

## Windows

Emily also runs on Windows 10 and 11 (64-bit). It is the same app: the "Hey Emily" wake word,
the hotkey, local speech recognition and voice, memory, file and code editing, running commands
(PowerShell), and controlling apps, media, volume and the screen. Calendar, contacts, mail
drafts, reminders and notes work through your Microsoft account (see
[Microsoft account on Windows](#microsoft-account-on-windows)). Messages (iMessage/SMS) and
Apple Shortcuts are macOS only.

Build and install:

```powershell
.\scripts\build-windows.ps1             # cargo build --release -p emily, with the folders sherpa needs
.\target\release\emily.exe install     # copies emily.exe to %LOCALAPPDATA%\Programs\Emily, starts it at login
emily keys set deepseek                # paste your API key (stored in Windows Credential Manager)
emily models download                  # speech, voice and wake-word models (~950 MB, once)
```

You need Rust (MSVC toolchain), the Visual Studio C++ build tools, CMake and LLVM (for
`bindgen`). Then look for the Emily icon in the notification area (click the `^` if it is
hidden).

What is different on Windows:

- Speech recognition runs on the CPU (no Metal).
- Files: your settings are in `%APPDATA%\emily\config.toml`, data and models in
  `%APPDATA%\emily`, logs in `%LOCALAPPDATA%\emily\logs`. `EMILY_DATA_DIR` and `EMILY_CONFIG`
  still work.
- The system voice is Windows SAPI (the voices in Settings > Time & language > Speech).
  Kokoro, the default voice, works the same as on a Mac.
- Notifications are tray balloons, shown as toasts by Windows.
- "Start at Login" writes the `Emily` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
  and can be switched off in Settings > Apps > Startup.
- Echo cancellation uses Windows' own canceller where the PC has one (most Windows 11 laptops);
  otherwise she uses the software echo check, and a headset works best.
- The speech libraries are DLLs next to `emily.exe`; `emily install` copies them too.
- Windows asks for microphone access the first time (Settings > Privacy & security > Microphone).

## Microsoft account on Windows

On Windows, Emily uses your Microsoft account (Outlook.com, Hotmail, or a work or school
Microsoft 365 account) for these tools: calendar (Outlook calendar), contacts, mail drafts
(saved in your Outlook Drafts folder; Emily never sends email), reminders (Microsoft To Do)
and notes (OneNote). The questions you ask are the same as on a Mac.

You make your own free app registration once. Emily does not use anyone else's.

1. Open <https://entra.microsoft.com> and sign in with your Microsoft account. (A personal
   account without a work or school directory: use <https://portal.azure.com> and search for
   "App registrations".)
2. Go to **App registrations**, then **New registration**.
3. Name: `Emily`. Supported account types: **Accounts in any organizational directory and
   personal Microsoft accounts**. Leave the redirect URI empty. Choose **Register**.
4. Copy the **Application (client) ID** from the overview page.
5. Open **Authentication**. Under **Advanced settings**, set **Allow public client flows** to
   **Yes**, then save. Do not create a secret.
6. Open **API permissions**, then **Add a permission**, **Microsoft Graph**, **Delegated
   permissions**, and add: `Calendars.ReadWrite`, `Contacts.Read`, `Mail.ReadWrite`,
   `Tasks.ReadWrite`, `Notes.ReadWrite`, `User.Read`. (`offline_access` is added for you at
   sign-in.) `Mail.ReadWrite` is only used to save drafts; Emily never asks for permission to
   send email.
7. Put the client ID in your config (`emily config edit`):

   ```toml
   [microsoft]
   client_id = "paste-the-application-client-id-here"
   # tenant = "common"    # personal and work accounts; "consumers" = personal only
   ```

8. Sign in:

   ```powershell
   emily account login
   ```

   Emily prints a web address and a short code. Open the address in your browser yourself, type
   the code, sign in and choose **Accept**. Emily never sees your password. The sign-in is kept
   in Windows Credential Manager. No restart is needed.

Other commands: `emily account status` (who is signed in) and `emily account logout` (forget
the sign-in on this computer). Work or school accounts may need an administrator to allow the
app; if sign-in says it needs approval, ask your administrator.

Without a client ID or a sign-in, these tools tell you to run `emily account login`.

## Talking to Emily

| To… | Do this |
|---|---|
| Start | Say **"Hey Emily"**, click the menu-bar icon, or hold **⌥ Space** |
| Follow up | Just keep talking within ~6 s after it answers. No wake word needed |
| Interrupt | Just start talking while it speaks, or say **"stop"** (or "Emily, stop", or "Hey Emily"), click the orb, or press ⌥ Space |
| Finish | Say **"stop"**, **"thanks"**, **"that's all"**, click the orb, or stay quiet |
| Wake word misses you? | Menu bar → **Train Wake Word for My Voice…** (or `emily wake calibrate`): say "Hey Emily" 3 times |
| Pause listening | Menu bar → Mode → **Click / hotkey only** or **Off** (the mic fully closes) |

The floating orb in the top-right corner shows what Emily **heard**. If it misheard you, you'll
see it immediately. Low-confidence transcripts get a small "?" and Emily double-checks before
doing anything costly.

Examples: *"What's the weather today?"* · *"How is Nvidia's stock doing?"* · *"Remember that
my sister's name is Lan."* · *"Think harder: should I rent or buy?"* · *"Write a Python script
that renames my photos by date."*

## What Emily can do

| Area | Examples |
|---|---|
| Web and facts | *"Search for the best phở in Hanoi"* (free DuckDuckGo search) · *"Summarize this page"* (reads your browser tab) |
| Numbers | *"What's 18% of 2,450,000?"* · *"60 miles in kilometers"* · *"100 dollars in dong"* (live rates) |
| Timers | *"Set a 10 minute pasta timer"* · *"Wake me at 7"* · *"How long is left?"* (spoken aloud when they ring, kept across restarts) |
| Reminders and calendar | *"Remind me tomorrow at 9 to call the bank"* · *"What's on my calendar Friday?"* · *"Add lunch with Lan at noon"* |
| Notes, contacts, mail | *"Make a note: …"* · *"Find my note about the trip"* · *"What's Lan's number?"* · *"Draft an email to …"* (a draft you send yourself) |
| Messages | *"Any new messages?"* · *"What did Lan say?"* · *"Text Lan I'm running late"*: Emily reads it back and sends only after you say yes |
| Your Mac | *"Play some jazz"* · *"Volume to 30"* · *"Open Safari"* · *"Dark mode"* · *"Lock the screen"* · *"Copy that"* · *"What does this error say?"* (reads the text on your screen, on-device) |
| Any app | *"In Preview, export this as PDF"* · *"Click Back in Safari"*: Emily reads the window and uses its buttons, menus and keys; anything destructive, or inside a dialog, she confirms first, and she never types passwords |
| Anything else | *"Run my Good Night shortcut"*: any Shortcut you made (smart home, Focus, …) |
| Files | *"Rename my Desktop screenshots"* · *"Delete old.txt from Downloads"* (asks first, goes to the Trash) · *"Change the title in that file"* |
| Big tasks | *"Research Vietnamese index funds"* · *"Write a chess program in Python"*: works in the background with live web data |

The first time Emily uses an app, macOS asks whether Emily may control it: choose **OK**. Some abilities need a switch in System Settings → Privacy & Security (turn on **Emily**, then restart her):

- **Full Disk Access**: to read your messages.
- **Screen & System Audio Recording**: to read the text on your screen.
- **Accessibility**: to click and type in other apps.

## Configuration

`~/.config/emily/config.toml` (open it from the menu: **Edit Config**, then **Reload Config**).
Everything has a sensible default; only set what you want to change.

```toml
[llm]
fast_profile = "fast"          # deepseek-flash: conversation
smart_profile = "smart"        # deepseek-v4-pro: ask_expert / deep_work

# Built-in profiles: fast = deepseek-flash, max_tokens 4096, reasoning_effort "none" (no thinking
# phase, so the first word arrives quickly); smart = deepseek-v4-pro, max_tokens 64000,
# reasoning_effort "high". reasoning_effort is none | low | medium | high | max, sent to
# OpenAI-compatible servers only (thinking tokens count toward max_tokens); leave it out for the
# provider default.
#
# deep_work (background jobs on the smart profile) thinks at "medium" by default, because "high"
# spends minutes planning before the first file. To change it: set tools.deep_work_effort, or give
# the smart profile a reasoning_effort other than the built-in "high" (deep_work then follows it).
# A job may still ask for low | medium | high itself.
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

[tts]
kanji_language = "ja"          # language of kanji-only text with no kana around it: "ja" | "zh"
japanese_speed = 1.0           # speed of the Japanese voice (VOICEVOX), 0.5–1.5; separate from speed

[tts.voices]                   # voices for other languages: "kokoro:<voice>", "system:<macOS voice>", "openai:<voice>", "voicevox:<speaker>/<style>"
ja = "voicevox:No.7/アナウンス"   # natural Japanese (emily models download voicevox); falls back to "system:Kyoko" if not installed

[assistant]
mode = "wake"                  # wake | click | off
wake_sensitivity = 0.5         # higher = wakes more easily
follow_up_secs = 12            # how long Emily keeps listening after a reply
# max_follow_ups = 0           # 0 = a conversation lasts as long as you keep talking
idle_unload_secs = 300         # unload the speech models after this long without a conversation (0 = never); idle memory ~150 MB instead of ~1.9 GB

[audio]
# During a conversation Emily's voice and your microphone go through macOS's echo canceller, so
# she does not hear herself and you can interrupt her just by talking. It uses the default
# microphone and speakers (naming an input_device or output_device turns it off) and lowers other
# apps' volume a little while a conversation lasts. A Bluetooth headset microphone is not used.
# Emily only counts sound as you talking over her when it is clearly louder than her own voice
# coming back. If she is interrupted twice by something that is not you, she stops listening for
# interruptions until the next conversation (the log says so).
echo_cancel = true             # false = plain microphone and speakers; only "stop"/"Hey Emily" interrupt
barge_in = true                # talk over Emily to interrupt her (needs echo_cancel)
headset_barge_in = true         # with a named headset input_device, talk over Emily on the plain microphone (stricter)
fast_end = true                # answer once you have been quiet ~0.5 s and she has understood (if you carry on, she takes it back)
only_my_voice = true           # after `emily voice enroll`, ignore other voices (videos, TV, people)

[agent]
# name = "Emily"               # what the assistant calls itself (system prompt, menu, notifications);
                               # keep wake_phrase in step: "hey <name>"
home_location = "Hanoi"
# trust = false                # true = "Do what I say without asking" (see Trust mode below)
```

For better system voices, download the **Enhanced** versions in System Settings →
Accessibility → Spoken Content → System Voice → Manage Voices.

Optional keys: `emily keys set finnhub` (free, for reliable stock prices), `emily keys set
tavily` or `brave` (web search), then set `[tools] web_search = "tavily"`.

## Trust mode

By default Emily asks you to say "yes" before she runs a command, changes a file outside her
workspace, deletes something or does a risky click. If that is too much, for example when you
code by voice, turn on **Trust mode**: Settings → "Do what I say without asking", the menu item
**Do What I Say Without Asking**, or `trust = true` under `[agent]` in the config.

With trust mode on, Emily does these at once, without asking:

- commands in the terminal (the "never allowed" list stays: `sudo`, disk erasing and the like);
- changing, writing, moving and deleting files in your workspace or under your home folder.
  Deleted files still go to the Trash (Recycle Bin) and `undo_change` still works. Protected
  places stay protected (`~/Library`, hidden folders, her own settings);
- switching the project folder;
- ordinary clicks, typing and keys in apps (not in the terminal, in automation tools or in
  messaging apps, and never in password fields or security prompts).

She still asks you first:

- before **sending a message** to someone, posting, paying or buying (including clicks on "Send",
  "Pay", "Buy", "Place Order");
- after she has **just read** a web page, an email, a message, text on your screen or a file from
  outside the workspace. That text could be trying to trick her, so she asks and tells you why
  ("because I just read a web page");
- when you set "Commands in the terminal" to read-only or never. Trust mode does not change that.

If she asks a question and you talk over it, a clear "yes" or "no" still counts as your answer,
as long as she had been speaking for about a second. She never asks about the same thing more
than twice.

## Commands

```
emily run            menu-bar app (what Emily.app runs)
emily listen         voice mode in the terminal (press Enter to talk), handy for debugging
emily chat | ask     text mode through the same agent
emily doctor         check keys, models, microphone, provider latency
emily setup          interactive first-run wizard
emily keys …         set / list / remove API keys (Keychain)
emily account …     Windows: sign in to your Microsoft account (login / status / logout)
emily models …       list / download models
emily memory …       list / show / search / forget / tidy (`--dry-run`) memories, or open the folder
emily wake calibrate teach the wake word your pronunciation (3 takes, ~10 s)
emily voice …        teach Emily your voice (enroll / test / status / forget)
emily install        copy Emily.app to Applications and start it at login
emily say | transcribe   test the voice or speech recognition
emily eval …         record your own voice and measure recognition on it
```

## Measuring with your voice

Change speech settings (model, languages, vocabulary, silence timing) on data, not on a hunch.
Record about 30 sentences once, then re-run the same recordings after every change. Everything
is local: the eval loads only the speech model, and never touches the Keychain or an API key.

```
emily eval record                  # read 30 English prompts; Enter starts, Enter (or 3 s of quiet) stops
emily eval record --prompts my.txt # add your own prompts, one per line
emily eval run --json              # score every recording, and save results/<time>.json
# ...change ~/.config/emily/config.toml (stt.model, stt.languages, stt.vocabulary, audio.end_silence_ms)...
emily eval run --json
emily eval compare A.json B.json   # what got better, what got worse
```

While recording: Enter records, `s` skips, `q` quits, `r` after a take records it again.
Takes are kept whole, with your natural pauses and at least 1.5 s of real silence at the end
(Enter stops, or 3 s of silence does), so they can be replayed through turn-taking timing.
Quitting is safe: run the same command to resume where you stopped (`--redo` offers recorded
prompts again; `--set NAME` keeps separate sets). Recordings are saved as 16 kHz mono WAV with a
`manifest.json` in `~/Library/Application Support/emily/evals/<set>/`. This is your voice, so
it stays outside the repo.

`eval run` transcribes with the configured model, languages, vocabulary and second-opinion
logic, as the live app does (only the previous-utterance context is omitted). Per item and in
total it reports word error rate (lower-cased, punctuation stripped), the detected language,
confidence, recognition time, and the simulated end-of-turn delay, plus the five worst items. The
end-of-turn column replays each recording through the voice-activity endpointing without
sleeping (`emily_audio::replay_endpointing`): it is the wait after your last word, and
`!cut` marks a recording where a mid-sentence pause was longer than `audio.end_silence_ms`.

## Only my voice

A video, the TV or another person nearby can talk to Emily by accident. Teach her your voice once,
and she ignores voices that are clearly not yours.

```
emily voice enroll    # read 6 short sentences aloud (about 1 minute, quiet room)
emily voice test      # say one sentence and see if Emily takes it as your voice
emily voice status    # is your voice saved?
emily voice forget    # delete your saved voice (you type "yes")
```

- The first `enroll` asks before it downloads a small voice model (29.6 MB). It runs on your Mac.
- If Emily cannot tell, she listens as usual. She only ignores a voice when it is clearly not yours.
- Your voice is saved as a list of numbers (not a recording) in
  `~/Library/Application Support/emily/voice_profile.json`, readable only by you.
- Turn it off with `only_my_voice = false` in the `[audio]` section of the config.
- No restart is needed: her next conversation uses your saved voice.

## Privacy

- Audio never leaves your Mac. Wake word, recognition and voice are all local.
- Only the transcribed text (plus relevant memories) is sent to your LLM provider.
- API keys live in the macOS Keychain, never in files or logs.
- Web pages and tool results are treated as untrusted. Instructions inside them are ignored, and
  file writes or memory changes need your confirmation in a later turn.
- Memories: `~/Library/Application Support/emily/memory/` (one markdown file each; the `.emily-index.sqlite` beside them is a cache you can delete). Memory search runs on your Mac; only the few memories relevant to what you said are sent to your LLM provider. The conversation log is trimmed to 90 days (`[memory] log_retention_days`).
  Logs: `~/Library/Logs/emily/`.

## Development

Rust workspace: `crates/emily-{core,audio,stt,tts,llm,memory,agent,wake,voiceid}` plus `app/`.
See `docs/ARCHITECTURE.md` (design), `docs/CONTRACTS.md` (module APIs), `docs/APP.md`,
`docs/SIRI_MODE.md`, `docs/PROMPT.md`.

```bash
cargo test --release --workspace
./scripts/install-dev.sh      # build, sign with a stable identity, install to ~/.local/bin
```

## Upgrading from the assistant's previous name

The assistant is now called **Emily** (the voice is female). The first run of any `emily` command
carries an existing installation over, once:

- The config folder, the data folder (models, memories, wake calibration) and the logs folder are
  renamed to `~/.config/emily`, `~/Library/Application Support/emily` and `~/Library/Logs/emily`.
  If both an old and a new folder exist, the old one is left alone and a warning is logged.
  `~/Documents/Emily` is the default workspace; an existing workspace folder from the previous
  name is still used when the new one does not exist (it is never moved).
- API keys stored in the Keychain under the previous service name are moved to the service `emily`
  the first time they are read.
- **Wake word**: "Hey Emily" (stop: "Emily stop"). Learned wake keywords
  (`assistant.wake_extra_keywords`) are tied to the phrase they were trained for; lines trained
  for another phrase are ignored (a warning in the log says so): run `emily wake calibrate` (or
  *Train Wake Word for My Voice…*) again. New lines are saved with an `@hey_emily` tag.
- `scripts/bundle.sh` then `emily install` installs `Emily.app` and registers the login item
  `dev.emily.agent`. It also asks a running old copy to quit, and removes the old app, the old login
  item and the old `~/.local/bin` command.
