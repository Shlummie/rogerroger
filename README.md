# Roger Roger

Hands-free voice control for [omp](https://omp.sh/) coding-agent sessions and the Tern terminal on Windows.
You say a wake word followed by a prompt or a command. Roger Roger delivers the prompt to an omp session
through a small omp extension, or carries out the command through Tern's console CLI. It runs in the tray.
It never takes keyboard focus, and it opens no windows while a fullscreen game is in front.

Speech runs on your PC by default. Wake words, voice activity detection, speech-to-text, and spoken
replies all run locally through [sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx). Cloud speech
models are used only if you add one yourself.

This is an unofficial personal project. It is not affiliated with omp, Tern, or any model provider.

## What it does

- **Wake word:** you can type any word or phrase, and no training is needed. Detection uses sherpa-onnx
  keyword spotting with two small models running side by side. A second check transcribes the wake window
  and confirms that the phrase was actually said. A push-to-talk hotkey and an optional end word
  ("... run the tests, over") are also available.
- **Speech-to-text:** NVIDIA Parakeet TDT 0.6B (int8) runs locally on the CPU. Silero VAD detects when you
  stop talking. Hotwords and "misheard word" replacements fix names that speech-to-text gets wrong.
- **omp control:** an omp extension (`bridge/omp/rogerroger-bridge.ts`) gives each omp session a local
  HTTP endpoint on 127.0.0.1, protected by a per-session token. It lets you:
  - send prompts and steer a running turn
  - stop a turn, switch models, or change the thinking level
  - run slash commands and edit the text box
  - answer omp's questions, plan reviews, and tool approvals by voice
  - hear replies read aloud, as short summaries or in full

  You address sessions by folder name ("tell web shop to run the tests", "switch to web shop two").
- **Tern control:** tabs, panes, sessions, and scrolling go through `tern.com`, run hidden. Roger Roger
  never types into a block that runs omp.
- **Interpreter:** anything that isn't a fixed phrase goes to a hidden omp session. That session has
  tools for reading state, operating omp and Tern, changing the app's settings, opening programs by name,
  and running hidden PowerShell commands. It asks for a spoken "yes" before anything destructive. When it
  handles the same words twice, they become a learned shortcut that later runs without the interpreter.
- **Spoken replies:** Windows voices, local sherpa-onnx voice models, or an API model you add.
  Supported APIs are any OpenAI-compatible speech endpoint and ElevenLabs. API keys are stored in Windows
  Credential Manager, never in the settings file.
- **Game mode:** Roger Roger detects when a fullscreen game or presentation is in front. During a game,
  actions that could bring a window forward are refused or need a spoken "yes" first. The process runs
  below normal priority, ONNX Runtime thread spinning is off, and the microphone is opened in shared
  mode.

## Layout

| Path | What it is |
| --- | --- |
| `crates/engine` | The engine: audio capture (WASAPI), wake words, VAD, speech-to-text, router, omp client, Tern adapter, interpreter, settings, history |
| `app/src-tauri`, `app/ui` | `rogerroger.exe`, the Tauri 2 tray app, with a plain HTML/CSS/JS settings window |
| `crates/roger` | `roger`, a headless console tool: devices, models, bridge install, a console listen loop |
| `bridge/omp` | The omp extension and its tests; `e2e.ts` is an end-to-end check against a real omp |
| `tools/focus-watch` | Diagnostic tool that logs foreground-window changes and game-mode inputs as JSON lines |
| `fixtures` | Test fixtures: tokenizer goldens and recorded Tern CLI output |

## Requirements

- Windows 10 or 11, x64. The code calls Win32 and WinRT APIs directly and does not build on other platforms.
- A recent stable Rust toolchain (edition 2024) with the MSVC target and Visual Studio Build Tools.
- The WebView2 runtime, for the settings window. Windows 11 includes it.
- [omp](https://omp.sh/), installed and run at least once so that its profile folder exists under
  `%USERPROFILE%\.omp`. The interpreter uses whatever model providers you have set up in omp.
- Optional: Tern, if you want to control a terminal. Roger Roger looks for `tern.com` on `PATH`, then
  in `%LOCALAPPDATA%\Programs\Tern`.
- Optional: [Bun](https://bun.sh/), for the JavaScript tests.
- About 535 MB of disk space for the speech models.

## Build

```powershell
cargo build --release -p rogerroger -p roger
```

sherpa-onnx is linked as shared libraries. Its DLLs are placed next to the executables in
`target\release`. If you move `rogerroger.exe` or `roger.exe`, move the DLLs with them.

## Set up and run

```powershell
# 1. Download the speech models into %LOCALAPPDATA%\rogerroger\models (resumable, sha256-checked)
target\release\roger.exe models download

# 2. Install the bridge extension into every omp profile, then restart your omp sessions
target\release\roger.exe omp install

# 3. Check which microphone will be used
target\release\roger.exe devices

# 4a. Console mode: listen with a wake word of your choice (the wake word is saved for next time)
target\release\roger.exe listen --wake "hey jarvis"

# 4b. Or start the tray app
target\release\rogerroger.exe
```

Other useful commands:

- `roger models status`
- `roger omp status`
- `roger omp uninstall`
- `roger listen --input file.wav`, which replays a 16 kHz mono WAV in place of the microphone
- `roger listen --dry-run`, which picks the session but sends nothing

Click the tray icon to open the settings window, or say "open settings".

## Configuration

- Settings are stored in `%APPDATA%\rogerroger\settings.json`. You can edit them in the settings window,
  through the tray menu, or by voice ("set thinking to high", "use Zira's voice").
- Models, history, logs, learned shortcuts, and bridge session files are stored in
  `%LOCALAPPDATA%\rogerroger`.
- Main settings:
  - wake words and their sensitivity
  - end word, push-to-talk key, and microphone
  - speech-to-text model and spoken-reply voice
  - the interpreter's model and thinking level
  - hotwords, misheard-word replacements, and your own fixed phrases
  - start at login
- **History:** each utterance is logged as one JSON line per day under `history\`. Saving wake-word audio
  is off by default. When you turn it on, clips stay on the PC and are deleted after 30 days.

## Tests

```powershell
cargo test                              # Rust unit tests (tests that need downloaded models skip without them)
bun test app/ui/main.test.js bridge/omp/bridge.test.ts
```

`bun bridge/omp/e2e.ts --expect "<text>" -- <command>` starts a real omp headlessly and checks that a
prompt arrives through the bridge. It makes one short model call with your omp credentials.

## Limits

- Windows only, English only.
- Version 0.1. Expect rough edges. The omp bridge targets the omp 18.x extension API, and the Tern
  adapter was written against Tern 0.9.7's CLI.
- Downloaded models keep their own licenses. Parakeet is CC-BY-4.0, the GigaSpeech wake-word model is
  Apache-2.0, and Silero VAD is MIT. The license of the zh-en wake-word model could not be verified (its
  archive ships no license file).
- If you add a cloud speech model, your audio or reply text goes to that provider. The app asks
  before it switches to one.

## License

MIT. See [LICENSE](LICENSE).
