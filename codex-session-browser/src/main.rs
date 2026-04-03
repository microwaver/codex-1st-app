use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, Local, Utc};
use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::WindowBuilder;
use walkdir::WalkDir;
use wry::WebViewBuilder;
use wry::http::Request;

fn main() {
    let sessions = match load_sessions() {
        Ok(sessions) => sessions,
        Err(err) => {
            eprintln!("{err}");
            Vec::new()
        }
    };

    let html = build_html(&sessions);

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Codex Session Browser")
        .with_inner_size(LogicalSize::new(1440.0, 920.0))
        .with_min_inner_size(LogicalSize::new(1080.0, 720.0))
        .build(&event_loop)
        .expect("failed to create window");

    let session_lookup = sessions
        .iter()
        .map(|session| {
            (
                session.id.clone(),
                SessionLaunchInfo {
                    cwd: session.cwd.clone(),
                    source_label: session.source_label.clone(),
                    resumable: session.resumable,
                    source_path: session.source_path.clone(),
                },
            )
        })
        .collect::<HashMap<_, _>>();

    let _webview = WebViewBuilder::new()
        .with_html(html)
        .with_ipc_handler(move |request: Request<String>| {
            if let Ok(message) = serde_json::from_str::<IpcMessage>(request.body()) {
                if message.kind == "open-session" {
                    if let Some(info) = session_lookup.get(&message.session_id) {
                        let _ = open_session_in_terminal(&message.session_id, info);
                    }
                } else if message.kind == "delete-session" {
                    if let Some(info) = session_lookup.get(&message.session_id) {
                        if confirm_delete(&message.session_id, info) {
                            if let Err(err) = delete_session_and_restart(&message.session_id, info) {
                                show_error_dialog("Delete failed", &err);
                            }
                        }
                    }
                }
            }
        })
        .build(&window)
        .expect("failed to build webview");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *control_flow = ControlFlow::Exit;
        }
    });
}

#[derive(Clone, Serialize)]
struct UiSession {
    id: String,
    title: String,
    preview: String,
    updated_label: String,
    source_label: String,
    originator: String,
    session_source: String,
    cwd: String,
    created_at: String,
    source_path: String,
    user_message_count: usize,
    total_message_count: usize,
    sort_timestamp: i64,
    resumable: bool,
    messages: Vec<UiMessage>,
}

#[derive(Clone, Serialize)]
struct UiMessage {
    role: String,
    text: String,
    timestamp: String,
    user_facing: bool,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(rename = "type")]
    record_type: String,
    payload: Value,
}

#[derive(Deserialize)]
struct SessionIndexEntry {
    id: String,
    #[serde(default)]
    thread_name: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct HistoryEntry {
    session_id: String,
    text: String,
}

#[derive(Deserialize)]
struct IpcMessage {
    kind: String,
    session_id: String,
}

#[derive(Clone)]
struct SessionLaunchInfo {
    cwd: String,
    source_label: String,
    resumable: bool,
    source_path: String,
}

fn load_sessions() -> Result<Vec<UiSession>, String> {
    let codex_home = codex_home()?;
    let history_map = load_history_map(&codex_home.join("history.jsonl"));
    let session_index_map = load_session_index_map(&codex_home.join("session_index.jsonl"));

    let mut session_files = Vec::new();
    let roots = [
        (codex_home.join("sessions"), "sessions"),
        (codex_home.join("archived_sessions"), "archived"),
    ];

    for (root, source_label) in roots {
        if !root.exists() {
            continue;
        }

        for entry in WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
        {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            session_files.push((path.to_path_buf(), source_label.to_string()));
        }
    }

    let mut sessions = Vec::new();
    for (path, source_label) in session_files {
        if let Some(session) =
            parse_session_file(&path, &source_label, &history_map, &session_index_map)
        {
            sessions.push(session);
        }
    }

    sessions.sort_by(|a, b| b.sort_timestamp.cmp(&a.sort_timestamp));
    Ok(sessions)
}

fn parse_session_file(
    path: &Path,
    source_label: &str,
    history_map: &HashMap<String, Vec<String>>,
    session_index_map: &HashMap<String, SessionIndexEntry>,
) -> Option<UiSession> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut session_id = derive_session_id_from_path(path);
    let mut cwd = String::from("-");
    let mut created_at_raw = String::new();
    let mut updated_at_raw = String::new();
    let mut originator = String::new();
    let mut session_source = String::new();
    let mut messages = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let Ok(record) = serde_json::from_str::<Envelope>(line) else {
            continue;
        };

        match record.record_type.as_str() {
            "session_meta" => {
                if let Some(id) = record.payload.get("id").and_then(Value::as_str) {
                    session_id = id.to_string();
                }
                if let Some(meta_cwd) = record.payload.get("cwd").and_then(Value::as_str) {
                    cwd = meta_cwd.to_string();
                }
                if let Some(ts) = record.payload.get("timestamp").and_then(Value::as_str) {
                    created_at_raw = ts.to_string();
                }
                if let Some(value) = record.payload.get("originator").and_then(Value::as_str) {
                    originator = value.to_string();
                }
                if let Some(value) = record.payload.get("source").and_then(Value::as_str) {
                    session_source = value.to_string();
                }
                if let Some(ts) = record.timestamp.as_deref() {
                    updated_at_raw = ts.to_string();
                }
            }
            "response_item" => {
                let Some(payload_type) = record.payload.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if payload_type != "message" {
                    continue;
                }

                let role = record
                    .payload
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("other")
                    .to_string();

                let text = extract_content_text(record.payload.get("content"));
                if text.trim().is_empty() {
                    continue;
                }

                let timestamp = record
                    .timestamp
                    .as_deref()
                    .map(format_timestamp)
                    .unwrap_or_else(|| "-".to_string());

                messages.push(UiMessage {
                    user_facing: matches!(role.as_str(), "user" | "assistant"),
                    role,
                    text,
                    timestamp,
                });
            }
            _ => {}
        }
    }

    let index_entry = session_index_map.get(&session_id);
    if updated_at_raw.is_empty() {
        updated_at_raw = index_entry
            .and_then(|entry| entry.updated_at.clone())
            .unwrap_or_else(|| created_at_raw.clone());
    }

    let user_messages: Vec<&UiMessage> = messages.iter().filter(|msg| msg.role == "user").collect();
    let title = index_entry
        .and_then(|entry| entry.thread_name.clone())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| {
            user_messages
                .first()
                .map(|msg| truncate_text(&msg.text, 54))
                .unwrap_or_else(|| path.file_name().unwrap_or_default().to_string_lossy().to_string())
        });

    let preview = build_preview(&session_id, history_map, &user_messages);
    let sort_timestamp = parse_sort_timestamp(&updated_at_raw)
        .or_else(|| parse_sort_timestamp(&created_at_raw))
        .unwrap_or(0);
    let resumable = session_source == "cli" || originator == "codex_cli_rs";

    Some(UiSession {
        id: session_id,
        title,
        preview,
        updated_label: if updated_at_raw.is_empty() {
            "-".to_string()
        } else {
            format_timestamp(&updated_at_raw)
        },
        source_label: source_label.to_string(),
        originator,
        session_source,
        cwd,
        created_at: if created_at_raw.is_empty() {
            "-".to_string()
        } else {
            format_timestamp(&created_at_raw)
        },
        source_path: path.display().to_string(),
        user_message_count: user_messages.len(),
        total_message_count: messages.len(),
        sort_timestamp,
        resumable,
        messages,
    })
}

fn build_preview(
    session_id: &str,
    history_map: &HashMap<String, Vec<String>>,
    user_messages: &[&UiMessage],
) -> String {
    if let Some(history) = history_map.get(session_id) {
        let preview = history
            .iter()
            .take(3)
            .map(|item| truncate_text(item, 90))
            .collect::<Vec<_>>()
            .join("\n");
        if !preview.trim().is_empty() {
            return preview;
        }
    }

    user_messages
        .iter()
        .take(3)
        .map(|message| truncate_text(&message.text, 90))
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_content_text(content: Option<&Value>) -> String {
    let Some(Value::Array(items)) = content else {
        return String::new();
    };

    items
        .iter()
        .filter_map(|item| {
            item.get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(ToOwned::to_owned)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn load_history_map(path: &Path) -> HashMap<String, Vec<String>> {
    read_jsonl(path, |line| serde_json::from_str::<HistoryEntry>(line).ok())
        .into_iter()
        .fold(HashMap::<String, Vec<String>>::new(), |mut acc, entry| {
            acc.entry(entry.session_id).or_default().push(entry.text);
            acc
        })
}

fn load_session_index_map(path: &Path) -> HashMap<String, SessionIndexEntry> {
    read_jsonl(path, |line| serde_json::from_str::<SessionIndexEntry>(line).ok())
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect()
}

fn read_jsonl<T>(path: &Path, mut parse: impl FnMut(&str) -> Option<T>) -> Vec<T> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);

    reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| parse(line.trim()))
        .collect()
}

fn parse_sort_timestamp(input: &str) -> Option<i64> {
    parse_datetime(input).map(|dt| dt.timestamp())
}

fn format_timestamp(input: &str) -> String {
    parse_datetime(input)
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| input.to_string())
}

fn parse_datetime(input: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(input)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
}

fn derive_session_id_from_path(path: &Path) -> String {
    let file_name = path.file_stem().unwrap_or_default().to_string_lossy();
    file_name
        .rsplit('-')
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("-")
}

fn truncate_text(input: &str, limit: usize) -> String {
    let normalized = input.replace('\n', " ");
    let count = normalized.chars().count();
    if count <= limit {
        return normalized;
    }
    normalized.chars().take(limit).collect::<String>() + "..."
}

fn codex_home() -> Result<PathBuf, String> {
    if let Ok(home) = env::var("HOME") {
        return Ok(PathBuf::from(home).join(".codex"));
    }
    if let Ok(home) = env::var("USERPROFILE") {
        return Ok(PathBuf::from(home).join(".codex"));
    }
    Err("Could not resolve the user's home directory. Set HOME or USERPROFILE.".to_string())
}

fn open_session_in_terminal(session_id: &str, info: &SessionLaunchInfo) -> Result<(), String> {
    if !info.resumable {
        return Err(
            "this session was created by Codex Desktop/VS Code, so `codex resume` cannot reopen it"
                .to_string(),
        );
    }

    let resume_command = if info.source_label == "archived" {
        format!("codex resume --all {}", sh_single_quote(session_id))
    } else {
        format!("codex resume {}", sh_single_quote(session_id))
    };

    #[cfg(target_os = "macos")]
    {
        let shell_command = format!("cd {} && {}", sh_single_quote(&info.cwd), resume_command);
        let apple_script = format!(
            "tell application \"iTerm\"\nactivate\ncreate window with default profile\n tell current session of current window\n  write text \"{}\"\n end tell\nend tell",
            applescript_escape(&shell_command)
        );

        Command::new("osascript")
            .arg("-e")
            .arg(apple_script)
            .spawn()
            .map_err(|err| format!("failed to open iTerm: {err}"))?;

        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        let command = format!("cd /d \"{}\" && {}", info.cwd.replace('"', "\"\""), resume_command);

        Command::new("cmd")
            .args(["/C", "start", "", "cmd", "/K", &command])
            .spawn()
            .map_err(|err| format!("failed to open cmd.exe: {err}"))?;

        return Ok(());
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = session_id;
        let _ = info;
        Err("opening a new terminal is only implemented for macOS and Windows".to_string())
    }
}

fn delete_session_and_restart(session_id: &str, info: &SessionLaunchInfo) -> Result<(), String> {
    let source_path = PathBuf::from(&info.source_path);
    if source_path.exists() {
        fs::remove_file(&source_path)
            .map_err(|err| format!("failed to delete session file {}: {err}", source_path.display()))?;
    }

    let codex_home = codex_home()?;
    remove_jsonl_entries_by_session_id(&codex_home.join("history.jsonl"), "session_id", session_id)?;
    remove_jsonl_entries_by_session_id(&codex_home.join("session_index.jsonl"), "id", session_id)?;

    let exe = env::current_exe()
        .map_err(|err| format!("failed to resolve current executable: {err}"))?;
    Command::new(exe)
        .spawn()
        .map_err(|err| format!("failed to relaunch app: {err}"))?;

    std::process::exit(0);
}

fn confirm_delete(session_id: &str, info: &SessionLaunchInfo) -> bool {
    let description = format!(
        "Delete this saved session?\n\nSession ID: {}\nFile: {}\n\nThis removes the session file and related history/index entries.",
        session_id,
        info.source_path
    );

    MessageDialog::new()
        .set_level(MessageLevel::Warning)
        .set_title("Delete selected session")
        .set_description(&description)
        .set_buttons(MessageButtons::OkCancel)
        .show()
        == MessageDialogResult::Ok
}

fn show_error_dialog(title: &str, description: &str) {
    let _ = MessageDialog::new()
        .set_level(MessageLevel::Error)
        .set_title(title)
        .set_description(description)
        .set_buttons(MessageButtons::Ok)
        .show();
}

fn remove_jsonl_entries_by_session_id(
    path: &Path,
    key: &str,
    session_id: &str,
) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }

    let file = File::open(path)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    let reader = BufReader::new(file);
    let mut kept_lines = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let keep = serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|value| value.get(key).and_then(Value::as_str).map(|id| id != session_id))
            .unwrap_or(true);

        if keep {
            kept_lines.push(line);
        }
    }

    let mut output = kept_lines.join("\n");
    if !output.is_empty() {
        output.push('\n');
    }

    fs::write(path, output)
        .map_err(|err| format!("failed to rewrite {}: {err}", path.display()))?;
    Ok(())
}

fn sh_single_quote(input: &str) -> String {
    format!("'{}'", input.replace('\'', r#"'"'"'"#))
}

fn applescript_escape(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

fn build_html(sessions: &[UiSession]) -> String {
    let sessions_json = serde_json::to_string(sessions).expect("failed to serialize sessions");

    format!(
        r#"<!DOCTYPE html>
<html lang="ko">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Codex Session Browser</title>
  <style>
    :root {{
      --bg: #0b1017;
      --panel: #121a25;
      --panel-2: #182332;
      --line: #2f435c;
      --text: #ecf3fb;
      --muted: #9db1c9;
      --blue: #6db4ff;
      --green: #8aefc3;
      --amber: #ffd08b;
      --rose: #ffb9cb;
    }}
    * {{ box-sizing: border-box; }}
    html, body {{
      margin: 0;
      width: 100%;
      height: 100%;
      background: radial-gradient(circle at top left, #1b2940 0%, #0b1017 42%, #070b10 100%);
      color: var(--text);
      font-family: -apple-system, BlinkMacSystemFont, "Apple SD Gothic Neo", "Malgun Gothic",
        "Segoe UI", "Noto Sans KR", "Noto Sans CJK KR", sans-serif;
    }}
    body {{ display: flex; flex-direction: column; }}
    .topbar {{
      display: flex;
      align-items: center;
      gap: 16px;
      padding: 16px 22px;
      border-bottom: 1px solid rgba(255,255,255,0.08);
      backdrop-filter: blur(18px);
      background: rgba(8, 12, 18, 0.72);
    }}
    .title {{
      font-size: 28px;
      font-weight: 750;
      letter-spacing: -0.04em;
    }}
    .subtitle {{
      color: var(--muted);
      font-size: 14px;
      flex: 1;
    }}
    .search {{
      width: 320px;
      max-width: 38vw;
      border: 1px solid rgba(255,255,255,0.1);
      background: #0f1722;
      color: var(--text);
      border-radius: 12px;
      padding: 10px 12px;
      outline: none;
    }}
    .layout {{
      display: grid;
      grid-template-columns: 390px 1fr;
      min-height: 0;
      flex: 1;
    }}
    .sidebar, .detail {{
      min-height: 0;
      overflow: auto;
    }}
    .sidebar {{
      border-right: 1px solid rgba(255,255,255,0.08);
      padding: 16px;
      background: linear-gradient(180deg, rgba(18,26,37,0.94), rgba(12,17,24,0.94));
    }}
    .detail {{
      padding: 22px;
    }}
    .sidebar-head {{
      display: flex;
      justify-content: space-between;
      align-items: baseline;
      margin-bottom: 12px;
      color: var(--muted);
      font-size: 13px;
    }}
    .hint {{ color: var(--muted); font-size: 12px; margin-bottom: 14px; }}
    .session-list {{
      display: flex;
      flex-direction: column;
      gap: 10px;
    }}
    .card {{
      padding: 14px;
      background: rgba(22, 32, 47, 0.88);
      border: 1px solid rgba(86, 110, 141, 0.28);
      border-radius: 16px;
      cursor: pointer;
      transition: transform 140ms ease, border-color 140ms ease, background 140ms ease;
    }}
    .card:hover {{
      transform: translateY(-1px);
      border-color: rgba(110, 180, 255, 0.65);
      background: rgba(29, 43, 63, 0.98);
    }}
    .card.selected {{
      border-color: var(--blue);
      background: linear-gradient(180deg, rgba(37, 60, 88, 0.95), rgba(24, 41, 60, 0.95));
      box-shadow: 0 0 0 1px rgba(109,180,255,0.24) inset;
    }}
    .card.disabled {{
      cursor: default;
      opacity: 0.82;
    }}
    .card.disabled:hover {{
      transform: none;
      border-color: rgba(86, 110, 141, 0.28);
      background: rgba(22, 32, 47, 0.88);
    }}
    .card-title-row {{
      display: flex;
      gap: 12px;
      align-items: flex-start;
      justify-content: space-between;
      margin-bottom: 8px;
    }}
    .card-title {{
      font-size: 17px;
      font-weight: 700;
      line-height: 1.35;
    }}
    .time {{
      color: var(--muted);
      font-size: 12px;
      white-space: nowrap;
    }}
    .cwd {{
      color: #8da7c8;
      font-size: 12px;
      margin-bottom: 8px;
      word-break: break-all;
    }}
    .preview {{
      color: #d7e2f0;
      font-size: 14px;
      white-space: pre-wrap;
      line-height: 1.5;
      margin-bottom: 10px;
    }}
    .pills {{
      display: flex;
      flex-wrap: wrap;
      gap: 6px;
    }}
    .pill {{
      display: inline-flex;
      align-items: center;
      border-radius: 999px;
      padding: 4px 10px;
      font-size: 12px;
      background: rgba(97, 128, 168, 0.22);
      color: #edf4ff;
    }}
    .detail-top {{
      display: flex;
      justify-content: space-between;
      gap: 16px;
      align-items: baseline;
      margin-bottom: 8px;
    }}
    .detail-title {{
      font-size: 32px;
      font-weight: 780;
      letter-spacing: -0.045em;
    }}
    .detail-meta {{
      display: flex;
      flex-wrap: wrap;
      gap: 8px;
      margin-bottom: 16px;
    }}
    .stat-list {{
      display: grid;
      gap: 10px;
      margin-bottom: 22px;
    }}
    .stat {{
      padding: 12px 14px;
      border-radius: 14px;
      background: rgba(18, 26, 37, 0.88);
      border: 1px solid rgba(255,255,255,0.08);
    }}
    .stat-label {{
      color: var(--muted);
      font-size: 12px;
      margin-bottom: 6px;
      text-transform: uppercase;
      letter-spacing: 0.08em;
    }}
    .stat-value {{
      white-space: pre-wrap;
      line-height: 1.5;
      word-break: break-word;
    }}
    .toggle {{
      display: inline-flex;
      gap: 8px;
      align-items: center;
      margin-bottom: 16px;
      color: var(--muted);
      font-size: 14px;
    }}
    .detail-actions {{
      display: flex;
      gap: 10px;
      margin-bottom: 18px;
    }}
    .danger-button {{
      border: 1px solid rgba(255, 128, 128, 0.35);
      background: rgba(99, 27, 35, 0.92);
      color: #fff0f2;
      border-radius: 12px;
      padding: 10px 14px;
      font-size: 14px;
      cursor: pointer;
    }}
    .danger-button:hover {{
      background: rgba(122, 31, 43, 0.98);
    }}
    .messages {{
      display: flex;
      flex-direction: column;
      gap: 12px;
      padding-bottom: 32px;
    }}
    .message {{
      border-radius: 16px;
      padding: 14px 16px;
      border: 1px solid rgba(255,255,255,0.08);
      white-space: pre-wrap;
      word-break: break-word;
      line-height: 1.6;
    }}
    .message.user {{ background: rgba(26, 49, 72, 0.95); border-color: rgba(132, 194, 255, 0.55); }}
    .message.assistant {{ background: rgba(27, 58, 52, 0.95); border-color: rgba(136, 234, 191, 0.45); }}
    .message.developer {{ background: rgba(70, 49, 25, 0.95); border-color: rgba(255, 204, 123, 0.45); }}
    .message.system {{ background: rgba(70, 30, 35, 0.95); border-color: rgba(255, 172, 188, 0.38); }}
    .message.other {{ background: rgba(44, 52, 62, 0.95); border-color: rgba(201, 210, 221, 0.2); }}
    .message-head {{
      display: flex;
      justify-content: space-between;
      gap: 12px;
      margin-bottom: 8px;
      font-size: 12px;
      text-transform: uppercase;
      letter-spacing: 0.08em;
      color: rgba(255,255,255,0.82);
    }}
    .empty {{
      color: var(--muted);
      padding: 32px 12px;
      text-align: center;
    }}
    @media (max-width: 980px) {{
      .layout {{ grid-template-columns: 1fr; }}
      .sidebar {{ max-height: 42vh; }}
    }}
  </style>
</head>
<body>
  <div class="topbar">
    <div class="title">Codex Session Browser</div>
    <div class="subtitle">Saved sessions, previews, and full conversation detail</div>
    <input id="search" class="search" placeholder="Search title, cwd, preview, or messages" />
  </div>
  <div class="layout">
    <aside class="sidebar">
      <div class="sidebar-head">
        <strong id="count"></strong>
        <span>Arrow keys move the cursor</span>
      </div>
      <div class="hint">Click a session or use Arrow Up / Arrow Down, Home, End</div>
      <div id="session-list" class="session-list"></div>
    </aside>
    <main class="detail">
      <div id="detail-root"></div>
    </main>
  </div>
  <script>
    const sessions = {sessions_json};
    let query = "";
    let selectedIndex = 0;
    let showInternal = false;

    function truncateMiddle(text, limit) {{
      if (!text || text.length <= limit) return text || "";
      const head = Math.floor(limit / 2);
      const tail = limit - head - 3;
      return text.slice(0, head) + "..." + text.slice(text.length - tail);
    }}

    function filteredSessions() {{
      const q = query.trim().toLowerCase();
      if (!q) return sessions;
      return sessions.filter((s) => {{
        const haystack = [
          s.title,
          s.preview,
          s.cwd,
          s.source_path,
          s.id,
          ...s.messages.slice(0, 40).map((m) => m.text)
        ].join("\\n").toLowerCase();
        return haystack.includes(q);
      }});
    }}

    function escapeHtml(text) {{
      return (text || "")
        .replaceAll("&", "&amp;")
        .replaceAll("<", "&lt;")
        .replaceAll(">", "&gt;");
    }}

    function render() {{
      const visible = filteredSessions();
      if (selectedIndex >= visible.length) {{
        selectedIndex = Math.max(0, visible.length - 1);
      }}

      document.getElementById("count").textContent = `${{visible.length}} sessions`;

      const listEl = document.getElementById("session-list");
      listEl.innerHTML = visible.map((session, index) => `
        <div class="card ${{index === selectedIndex ? "selected" : ""}} ${{session.resumable ? "" : "disabled"}}" data-index="${{index}}">
          <div class="card-title-row">
            <div class="card-title">${{escapeHtml(session.title)}}</div>
            <div class="time">${{escapeHtml(session.updated_label)}}</div>
          </div>
          <div class="cwd">${{escapeHtml(truncateMiddle(session.cwd, 58))}}</div>
          <div class="preview">${{escapeHtml(session.preview || "No user-facing preview found")}}</div>
          <div class="pills">
            <span class="pill">${{session.total_message_count}} msgs</span>
            <span class="pill">${{session.user_message_count}} user</span>
            <span class="pill">${{escapeHtml(session.source_label)}}</span>
            <span class="pill">${{session.resumable ? "cli-resumable" : "view-only"}}</span>
          </div>
        </div>
      `).join("");

      listEl.querySelectorAll(".card").forEach((el) => {{
        el.addEventListener("click", () => {{
          selectedIndex = Number(el.dataset.index);
          render();
        }});

        el.addEventListener("dblclick", () => {{
          selectedIndex = Number(el.dataset.index);
          const session = visible[selectedIndex];
          if (session && session.resumable) {{
            window.ipc.postMessage(JSON.stringify({{
              kind: "open-session",
              session_id: session.id
            }}));
          }}
          render();
        }});
      }});

      const detailEl = document.getElementById("detail-root");
      const selected = visible[selectedIndex];
      if (!selected) {{
        detailEl.innerHTML = `<div class="empty">No sessions matched the current filter.</div>`;
        return;
      }}

      const messages = selected.messages
        .filter((m) => showInternal || m.user_facing)
        .map((m) => `
          <div class="message ${{m.role}}">
            <div class="message-head">
              <span>${{escapeHtml(m.role)}}</span>
              <span>${{escapeHtml(m.timestamp)}}</span>
            </div>
            <div>${{escapeHtml(m.text)}}</div>
          </div>
        `)
        .join("");

      detailEl.innerHTML = `
        <div class="detail-top">
          <div class="detail-title">${{escapeHtml(selected.title)}}</div>
          <div class="time">${{escapeHtml(selected.updated_label)}}</div>
        </div>
        <div class="detail-meta">
          <span class="pill">session ${{escapeHtml(selected.id)}}</span>
          <span class="pill">${{escapeHtml(truncateMiddle(selected.source_path, 96))}}</span>
          <span class="pill">${{selected.resumable ? "click or Enter opens in iTerm" : "read-only session"}}</span>
        </div>
        <div class="stat-list">
          <div class="stat">
            <div class="stat-label">Session ID</div>
            <div class="stat-value">${{escapeHtml(selected.id)}}</div>
          </div>
          <div class="stat">
            <div class="stat-label">Created</div>
            <div class="stat-value">${{escapeHtml(selected.created_at)}}</div>
          </div>
          <div class="stat">
            <div class="stat-label">Working Directory</div>
            <div class="stat-value">${{escapeHtml(selected.cwd)}}</div>
          </div>
          <div class="stat">
            <div class="stat-label">Conversation Preview</div>
            <div class="stat-value">${{escapeHtml(selected.preview || "No user-facing preview found")}}</div>
          </div>
          <div class="stat">
            <div class="stat-label">Session Source</div>
            <div class="stat-value">${{escapeHtml(selected.session_source || "-")}} / ${{escapeHtml(selected.originator || "-")}}</div>
          </div>
        </div>
        <label class="toggle">
          <input id="show-internal" type="checkbox" ${{showInternal ? "checked" : ""}} />
          <span>Show internal system/developer messages</span>
        </label>
        <div class="detail-actions">
          <button id="delete-session" class="danger-button">Delete selected session</button>
        </div>
        <div class="messages">
          ${{messages || `<div class="empty">No displayable messages in this session.</div>`}}
        </div>
      `;

      const toggle = document.getElementById("show-internal");
      if (toggle) {{
        toggle.addEventListener("change", (event) => {{
          showInternal = event.target.checked;
          render();
        }});
      }}

      const deleteButton = document.getElementById("delete-session");
      if (deleteButton) {{
        deleteButton.addEventListener("click", () => {{
          window.ipc.postMessage(JSON.stringify({{
            kind: "delete-session",
            session_id: selected.id
          }}));
        }});
      }}
    }}

    document.getElementById("search").addEventListener("input", (event) => {{
      query = event.target.value;
      selectedIndex = 0;
      render();
    }});

    window.addEventListener("keydown", (event) => {{
      const visible = filteredSessions();
      if (!visible.length) return;

      if (event.key === "ArrowDown") {{
        selectedIndex = Math.min(selectedIndex + 1, visible.length - 1);
        event.preventDefault();
        render();
      }} else if (event.key === "ArrowUp") {{
        selectedIndex = Math.max(selectedIndex - 1, 0);
        event.preventDefault();
        render();
      }} else if (event.key === "Home") {{
        selectedIndex = 0;
        event.preventDefault();
        render();
      }} else if (event.key === "End") {{
        selectedIndex = visible.length - 1;
        event.preventDefault();
        render();
      }} else if (event.key === "Enter") {{
        const session = visible[selectedIndex];
        if (session && session.resumable) {{
          window.ipc.postMessage(JSON.stringify({{
            kind: "open-session",
            session_id: session.id
          }}));
        }}
      }}
    }});

    render();
  </script>
</body>
</html>"#
    )
}
