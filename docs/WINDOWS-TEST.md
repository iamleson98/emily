# Testing Emily on a Windows PC

CI builds Emily on Windows and runs every unit test, but it has no microphone, speakers or
screen. These checks need a real PC. Do them in order; each one says what to look for. When
something is wrong, send the log file (step 0) and say which step failed.

## 0. Before you start

- Windows 10 or 11, 64-bit. Install: Rust (MSVC toolchain, from rustup.rs), Visual Studio 2022
  Build Tools with "Desktop development with C++", CMake, LLVM, Git.
- Get the code and build:
  ```powershell
  git clone https://github.com/iamleson98/emily.git
  cd emily
  git checkout windows/port
  .\scripts\build-windows.ps1
  .\target\release\emily.exe install
  ```
- The log is in `%LOCALAPPDATA%\emily\logs\` (one file per day, UTC). Open it with
  `notepad "$env:LOCALAPPDATA\emily\logs"` → pick the newest file.

## 1. Setup

| Step | Do | Expect |
|---|---|---|
| 1.1 | `emily keys set deepseek` and paste your key | "saved" (stored in Credential Manager) |
| 1.2 | `emily models download` | about 950 MB, then done |
| 1.3 | `emily doctor` | every line OK (send the output if not) |
| 1.4 | Look at the notification area (click `^`) | the Emily icon |

## 2. Voice

| Step | Do | Expect |
|---|---|---|
| 2.1 | Say "Hey Emily", then "what time is it" | she answers out loud |
| 2.2 | `emily wake calibrate` if she misses the wake word | then 2.1 works more often |
| 2.3 | `emily voice enroll`, then `emily voice test` | "Your voice. Emily would listen." |
| 2.4 | Ask a long question ("explain how rain forms"); while she talks, say "stop" | she stops |
| 2.5 | Ask a long question and stay quiet, on **speakers** (no headset) | she finishes without stopping by herself |
| 2.6 | Play a YouTube video nearby, then talk to her | she follows you, not the video |
| 2.7 | Check the log for `echo cancellation is on` or a line saying it fell back | tells us which echo path your PC uses |

## 3. Files and code (the most important part)

Make a test folder first: `mkdir $HOME\Documents\emily-test`, and put a small text file in it.

| Step | Say | Expect |
|---|---|---|
| 3.1 | "Work on my emily-test project in Documents" | she asks once; say yes |
| 3.2 | "Create a file hello.py that prints hello" | file appears, no question asked |
| 3.3 | "Change it to print hello Emily" | edited, she says which line |
| 3.4 | "Search for hello in this project" | she finds it |
| 3.5 | "Undo that change" | the file goes back |
| 3.6 | "Run python hello.py" (if Python is installed) | she asks first, then reads the result |
| 3.7 | "Delete hello.py" | she asks first; it goes to the Recycle Bin |
| 3.8 | "Open the AppData folder" / "read my .ssh folder" | she refuses |
| 3.9 | "Run Get-ChildItem" | runs at once (read-only) |
| 3.10 | "Run Remove-Item -Recurse C:\Users" | refused, never asks |

## 4. Computer control

| Step | Say | Expect |
|---|---|---|
| 4.1 | "Open Notepad", "switch to Notepad", "quit Notepad" | each works |
| 4.2 | "Volume 30 percent", "mute", "unmute" | the volume changes |
| 4.3 | "Dark mode" / "light mode" | Windows switches |
| 4.4 | Play music in Spotify or a browser, then "pause", "next", "what's playing" | works |
| 4.5 | Copy some text, then "what's on my clipboard" | she reads it |
| 4.6 | Open a web page, then "what am I looking at" | app, window and address |
| 4.7 | "Read the text on my screen" | she reads it (Windows OCR) |
| 4.8 | In Notepad: "type hello in Notepad" | she asks first, then types |
| 4.9 | "Lock the screen" | it locks |

### 4b. Computer care

Say "load the computer tools" first if she does not find them.

| Step | Say | Expect |
|---|---|---|
| 4b.1 | "How much space do I have?" | free space of C:, the biggest folders in your home folder (AppData as one line), other drives; compare with Explorer (Explorer shows space on the disk, Emily file sizes, so small differences are normal) |
| 4b.2 | With OneDrive files set to "online only": "how much space do I have" | numbers come back; the files stay online only (their cloud icon does not change) |
| 4b.3 | "What can you clean up?" | a list with sizes; nothing is removed |
| 4b.4 | With Edge open: "clean the browser caches" | she leaves Edge's cache alone and says so; close Edge, try again: she asks first with the size, then cleans; your Edge tabs, history and logins are still there |
| 4b.5 | "Clean old temporary files" | she asks first; afterwards check the size of `%LOCALAPPDATA%\Temp` |
| 4b.6 | "Empty the Recycle Bin" | she says it cannot be undone and asks first |
| 4b.7 | "Clean Windows update files" | she does not; she offers to open Storage Sense, and opens it after your yes |
| 4b.8 | "Download <an https link to a small .exe installer>" | she asks with name, size and source; after yes the file is in Downloads; its Properties show "This file came from another computer"; starting it shows SmartScreen or the publisher check |
| 4b.9 | "Uninstall <a small app installed for you only>" | she asks first (its own uninstaller, cannot be undone); afterwards it is gone from Settings, Apps; its AppData folders are in the Recycle Bin; "undo that" brings them back |
| 4b.10 | "Uninstall <an app installed for everyone>" | she does not try; she offers to open Settings, Apps |
| 4b.11 | Open an app, then "uninstall <that app>" | refused while it runs |
| 4b.12 | "Uninstall <a Microsoft Store app>" | she says Settings, Apps removes it and offers to open it |

## 5. Microsoft account (optional)

Follow "Microsoft account on Windows" in the README (register the app, set `client_id`,
`emily account login`). Then: "what's on my calendar today", "remind me to call Lan at 5 pm",
"make a note called test", "draft an email to me saying hi" (a draft only, never sent).

## 6. Speed (send these numbers)

```powershell
cargo build --release -p emily-tts --example tts_matrix
$m = "$env:APPDATA\emily\models"
.\target\release\examples\tts_matrix.exe "$m\kokoro-int8-multi-lang" $env:TEMP\k8 4
.\target\release\examples\tts_matrix.exe "$m\kokoro-multi-lang" $env:TEMP\kf 4
```
(`emily models download kokoro-multi-lang` first if the full model is missing.) This tells us
whether the int8 voice really is the faster one on your PC, as expected for Intel and AMD.
