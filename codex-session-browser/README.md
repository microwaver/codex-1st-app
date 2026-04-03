# Codex Session Browser

Rust desktop app for browsing saved Codex sessions on macOS and Windows.

## What it does

- scans `~/.codex/sessions` and `~/.codex/archived_sessions`
- reads `history.jsonl` for quick previews
- shows a keyboard-friendly session list
- renders conversation detail for the selected session
- supports `Arrow Up`, `Arrow Down`, `Home`, and `End`
- opens a double-clicked or selected session in a new terminal with `codex resume <session_id>`
- lets you delete the selected saved session from the detail panel
- hides internal messages by default

## UI stack

- this version uses `wry` webview rendering instead of `egui`
- Korean text is rendered by the operating system webview engine
- macOS uses `WKWebView`
- Windows uses `WebView2`

## Build

You need a Rust toolchain installed.

```bash
cargo run
```

Release build:

```bash
cargo build --release
```

## Controls

- `Arrow Up / Arrow Down`: move the highlighted session inside the app
- `Home / End`: jump to the first or last visible session
- click a session card: select it inside the app
- double-click a session card: open that session in a new terminal
- `Enter`: open the currently highlighted session in a new terminal
- `Delete selected session`: remove the selected saved session and reload the app
- use the search box to filter by title, cwd, preview, or message text

## Notes

- the app resolves the Codex directory from `HOME` on macOS/Linux and `USERPROFILE` on Windows
- if your Codex storage location differs, adjust `codex_home()` in `src/main.rs`
- on Windows, `WebView2` runtime is required for `wry`
- this repository was generated without local build verification because the current environment does not have Rust installed
