# Freefall tray app for Windows

A tray icon and a global shortcut in front of `freefall-windows`. Stage 1 of
the Windows app: typed requests in **Dry run** and **Guide** mode. Voice,
Drive mode and the on-screen companion come in later stages.

```
freefall-tray.exe   (this crate)  tray icon, Ctrl+Shift+Space, request box, log, consent
      │ starts once, keeps while the app runs
      ├── brain (bundled python.exe, or one you already run)
      │ runs once per request, with the brain's URL and owner token
      └── freefall-windows.exe  (unchanged)  capture, UI Automation, Esc twice
```

## What it does

- **Tray icon.** Left click shows or hides the window. Right click opens the
  menu: Ask Freefall, Dry run or Guide, Stop the current request, Quit.
- **Ctrl+Shift+Space** opens the request box from any app. Type, press
  Enter. Esc hides the window. Esc twice stops a running request (the
  client's own stop, as in the terminal).
- **Brain.** Started once when the app starts (the bundled brain of an
  install, with a fresh owner token, so every run proves it talks to that
  brain), and stopped when you quit. A Freefall brain that already listens on
  8765 (`freefall-brain.cmd`, `freefall serve`) is used as it is.
- **Consent before the first frame.** Before each request the app runs the
  client's connection check (no frame), reads who the brain shares with, and
  asks with a Yes/No box the first time and whenever that list changes. Only
  after a yes does it run the request with `--yes`.

Drive mode (real mouse and keyboard) is not offered: `freefall-windows`
refuses it until a consent screen exists and its drive fixes have run on a
real desktop (`clients/core/src/runner.rs`, TODO(drive)).

## Build and run on Windows

Needs Rust (rustup, MSVC toolchain with the Visual Studio C++ Build Tools)
and Python 3.11 or later.

```powershell
# 1. Build the client and the tray app (from the repo root)
cargo build --manifest-path clients\Cargo.toml -p freefall-windows -p freefall-windows-app

# 2. In a second terminal: a brain. The demo model needs no key and only does dry runs.
python -m venv .venv
.venv\Scripts\pip install -e .
.venv\Scripts\freefall serve --provider fake:demo --decider local
#    With a real model instead, set its key first, for example:
#    $env:ANTHROPIC_API_KEY = "..." ; .venv\Scripts\freefall serve

# 3. Start the tray app (it finds freefall-windows.exe next to itself)
clients\target\debug\freefall-tray.exe
```

Then press Ctrl+Shift+Space, type `scroll down` and press Enter. Expect the
consent box, then lines such as `c_000000000001 ok=true` and `Done.` in the
log.

If a build fails with `LNK1104` on long paths, set
`$env:CARGO_TARGET_DIR = "C:\ft"` and run from `C:\ft\debug\` instead.

## Tests

`cargo test -p freefall-windows-app` runs on any OS: the client's
arguments (checked against the client's own parser), the sharing line, when
consent is asked, exit codes, the brain choice, and (on Unix) the process
runner against a fake client. The Win32 file (`src/win.rs`) compiles on
Windows only; CI checks it with clippy for `x86_64-pc-windows-msvc`.
