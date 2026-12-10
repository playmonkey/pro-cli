# MultiTab Console

A small tabbed terminal for Windows built with Rust, `eframe`/`egui`, `portable-pty`, and `vt100`.

Each tab runs its own PTY-backed shell session. The app keeps tab state local, uses an allow-listed set of shells, and can restore the previous session on startup.

## Features

- Multiple terminal tabs (up to 32)
- Per-tab shell selection: Command Prompt (`cmd.exe`), Windows PowerShell (`powershell.exe`), PowerShell 7+ (`pwsh.exe`)
- Per-tab color themes
- Per-tab working directory tracking
- Per-tab command history (Up/Down recall, persisted per tab)
- Session restore prompt on startup
- Saved SSH profiles and SSH tab launching via `ssh.exe`
- Mouse text selection and clipboard copy/paste
- Local session persistence (no network access)

## How it works

- **UI**: `eframe`/`egui` renders the tab strip, controls, and terminal surface.
- **Terminal emulation**: `vt100` parses terminal output and maintains screen state (cells, colors, cursor, scrollback).
- **PTY/shell process**: `portable-pty` opens a PTY and spawns the selected shell. Output is read on a background thread and fed into the VT100 parser; keyboard/paste input is written to the PTY on a background writer thread.
- **Shell allow-list**: shells are selected from a compiled-in allow-list (`cmd`, `powershell`, `pwsh`). Session data cannot introduce arbitrary programs.
- **Working directory tracking**: the app updates a tab's current directory from shell-reported OSC 9;9/OSC 7 paths and also uses local command parsing (`cd`/`chdir`/`Set-Location`, etc.) as a fallback.
- **Session persistence**: tab/session data is serialized to `session.json` in the per-user app data directory. Loaded data is validated and capped before use (tab count, title/field lengths, history size, font size).
- **Security model**: `unsafe` is forbidden, there is no network access and no dynamic code loading. Saved session data is treated as untrusted input and is not executed.

## Requirements

- Windows (primary target)
- Rust toolchain (Rust 1.75+ as specified in `Cargo.toml`)

## Build and run

From the project root:

```powershell
# Debug run
cargo run

# Release build
cargo build --release

# Run release binary
.\target\release\multitabconsole.exe
```

## Usage

### Tabs and shells

- Use **+ New tab** to open a tab with the selected shell.
- Use the shell dropdown to choose the default shell for new tabs.
- Use **Close tab** to close the active tab.

Keyboard shortcuts:

- `Ctrl+Shift+T` - new tab
- `Ctrl+Shift+W` - close active tab
- `Ctrl+Tab` - next tab

### Themes and font

- Use the theme picker to change the active tab's theme.
- Use `A-` / `A+` to adjust font size.

### Command history

- In a normal shell prompt (not a full-screen terminal app), `Up`/`Down` navigates that tab's local command history.
- History is stored per tab and saved with the session.

### Copy and paste

- **Select text**: click and drag with the left mouse button.
- **Copy**: right-click -> `Copy`, or press `Ctrl+Shift+C`. `Ctrl+C` copies when text is selected; when no text is selected, `Ctrl+C` is sent to the shell as interrupt.
- **Paste**: right-click -> `Paste`, or press `Ctrl+V`.
- **Select all / Clear selection**: available from the right-click context menu (`Esc` also clears selection).

### SSH profiles

- Open **SSH Manager** to add/save SSH profiles (name, user, host, port, extra args).
- Launch a saved profile to open an SSH session in a new tab.
- SSH launching uses `ssh.exe` (Windows OpenSSH when available).

## Session data

The session file is stored in the per-user application data directory:

- `.../MultiTabConsole/session.json` (via the `directories` crate `ProjectDirs` location)

Saved data includes UI/session state such as tabs, theme selection, font size, working directories, SSH profiles, and per-tab history. Values are sanitized and capped on load.

## Notes

- This project is intended as a local desktop terminal app. It does not include remote telemetry or network features.
- If you change code, run:

```powershell
cargo test
cargo build --release
```
