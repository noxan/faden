//! Claude Code adapter: one line of `claude -p --output-format stream-json --verbose` in, events out.

use crate::daemon::Inbox;
use crate::event::{Arg, Event, SlashCommand, Usage, Window};
use crate::handoff::Message;
use crate::proto::Harness;
use anyhow::{Context, bail};
use serde_json::{Value, json};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};

/// Pure mapping of one stdout line. Unknown lines (hooks, rate limits, state changes) yield nothing.
pub fn parse_line(line: &str) -> Vec<Event> {
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return vec![Event::Error {
                message: format!("bad json from claude: {e}"),
            }];
        }
    };
    let blocks = || {
        v["message"]["content"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    match (v["type"].as_str(), v["subtype"].as_str()) {
        (Some("system"), Some("init")) => vec![Event::SessionStarted {
            session_id: str_of(&v["session_id"]),
        }],
        // The answer to our `initialize` request, outside any turn.
        (Some("control_response"), _) if v["response"]["request_id"] == "init" => {
            let r = &v["response"]["response"];
            let list = |k: &str| r[k].as_array().cloned().unwrap_or_default();
            let models: Vec<Arg> = list("models")
                .iter()
                .map(|m| Arg {
                    value: str_of(&m["value"]),
                    description: format!(
                        "{} · {}",
                        str_of(&m["displayName"]),
                        str_of(&m["description"])
                    ),
                })
                .collect();
            let commands = list("commands")
                .iter()
                .map(|c| {
                    let name = str_of(&c["name"]);
                    SlashCommand {
                        args: if name == "model" {
                            models.clone()
                        } else {
                            vec![]
                        },
                        description: short(&str_of(&c["description"])),
                        hint: c["argumentHint"]
                            .as_str()
                            .filter(|h| !h.is_empty())
                            .map(String::from),
                        name,
                    }
                })
                .collect();
            vec![Event::Commands { commands }]
        }
        (Some("assistant"), _) => blocks()
            .iter()
            .filter_map(|b| match b["type"].as_str() {
                Some("text") => Some(Event::Text {
                    text: str_of(&b["text"]),
                }),
                Some("tool_use") => Some(Event::ToolStarted {
                    id: str_of(&b["id"]),
                    name: str_of(&b["name"]),
                    input: b["input"].clone(),
                }),
                _ => None, // thinking blocks: not shown yet
            })
            .collect(),
        (Some("user"), _) => blocks()
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| Event::ToolFinished {
                id: str_of(&b["tool_use_id"]),
                output: tool_output(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            })
            .collect(),
        // A turn always ends with TurnCompleted; a failed one is preceded by Error.
        (Some("result"), subtype) => {
            let done = Event::TurnCompleted {
                usage: v.get("usage").cloned(),
            };
            if v["is_error"] == true {
                // `errors` holds the reason (e.g. unknown session); `result` the model's text.
                let message = match v["errors"].as_array() {
                    Some(errs) if !errs.is_empty() => {
                        errs.iter().map(str_of).collect::<Vec<_>>().join("; ")
                    }
                    _ => v["result"].as_str().or(subtype).unwrap_or("failed").into(),
                };
                vec![Event::Error { message }, done]
            } else {
                vec![done]
            }
        }
        (Some("rate_limit_event"), _) => {
            // `unifiedWindows` is absent on some events: nothing to report then.
            let w = &v["rate_limit_info"]["unifiedWindows"];
            let window = |k: &str| {
                Some(Window {
                    pct: w[k]["utilization"].as_f64()? * 100.0,
                    resets_at: w[k]["resetsAt"].as_u64(),
                })
            };
            let (five_hour, weekly) = (window("five_hour"), window("seven_day"));
            match five_hour.is_some() || weekly.is_some() {
                true => vec![Event::Usage(Usage {
                    harness: Harness::Claude,
                    five_hour,
                    weekly,
                })],
                false => vec![],
            }
        }
        _ => vec![],
    }
}

/// The transcript of an existing session, as events: what a resumed chat starts with.
pub fn history(session: &str) -> anyhow::Result<Vec<Event>> {
    Ok(history_from(&std::fs::read_to_string(transcript(
        session,
    )?)?))
}

/// `~/.claude/projects/*/<session>.jsonl`.
pub fn transcript(session: &str) -> anyhow::Result<PathBuf> {
    check_session_id(session)?;
    let projects = std::env::home_dir()
        .context("no home dir")?
        .join(".claude/projects");
    for dir in std::fs::read_dir(&projects)
        .with_context(|| format!("cannot read {}", projects.display()))?
    {
        let path = dir?.path().join(format!("{session}.jsonl"));
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("no transcript for session {session}")
}

/// A Claude Code or Codex session open in a terminal (or Conductor) on this machine.
pub struct Terminal {
    pub harness: Harness,
    pub session: String,
    pub cwd: PathBuf,
    pub name: String,
    pub pid: u32,
    /// Run by Conductor, not a terminal; then the fields below come from Conductor.
    pub conductor: bool,
    /// The session that started this one.
    pub parent: Option<String>,
    pub busy: bool,
    /// Waits for the human: a question, plan or permission.
    pub waiting: bool,
    /// Conductor's workspace status, if one faden knows.
    pub status: Option<crate::proto::ChatStatus>,
}

/// The sessions open in a terminal here, from `~/.claude/sessions/<pid>.json`.
// shortcut: one `kill -0` process per session file; use libc::kill if scans get frequent or many.
pub fn terminals() -> Vec<Terminal> {
    let Some(dir) = std::env::home_dir().map(|h| h.join(".claude/sessions")) else {
        return vec![];
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![]; // no Claude Code here
    };
    entries
        .filter_map(|e| {
            let path = e.ok()?.path();
            let v: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            // "cli" is a human's terminal; faden's own harnesses run as "sdk-cli".
            if v["entrypoint"] != "cli" || check_session_id(v["sessionId"].as_str()?).is_err() {
                return None;
            }
            // A crashed process leaves its file behind.
            let pid = v["pid"].as_u64()? as u32;
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            alive.then(|| Terminal {
                harness: Harness::Claude,
                session: str_of(&v["sessionId"]),
                cwd: PathBuf::from(str_of(&v["cwd"])),
                name: str_of(&v["name"]),
                pid,
                conductor: false,
                parent: None,
                busy: false,
                waiting: false,
                status: None,
            })
        })
        .collect()
}

/// Bring the terminal running `session` to the front, or reopen the session in a new terminal
/// window when none runs it. On the daemon's machine, so it is the human's screen there.
// shortcut: Ghostty is the only terminal focused by tab or opened anew; others only come to the
// front. Add Terminal.app/iTerm2 (both script tabs by tty) when someone uses them.
pub fn reveal(harness: Harness, session: &str, cwd: &Path) -> anyhow::Result<()> {
    check_session_id(session)?;
    let run = |cmd: &str, args: &[&str]| -> anyhow::Result<String> {
        let out = std::process::Command::new(cmd).args(args).output()?;
        if !out.status.success() {
            bail!("{cmd}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let ghostty = Path::new("/Applications/Ghostty.app");
    let open = match harness {
        Harness::Claude => terminals(),
        Harness::Codex => crate::codex::terminals(),
    };
    let Some(t) = open.into_iter().find(|t| t.session == session) else {
        if !ghostty.is_dir() {
            bail!("no terminal runs this session, and Ghostty isn't installed to reopen it");
        }
        // Through the login shell, which knows where the CLI is; the id is checked above.
        let shell = std::env::var("SHELL").unwrap_or("/bin/zsh".into());
        let dir = format!("--working-directory={}", cwd.display());
        let resume = match harness {
            Harness::Claude => format!("claude --resume {session}"),
            Harness::Codex => format!("codex resume {session}"),
        };
        run(
            "open",
            &[
                "-na",
                "Ghostty.app",
                "--args",
                &dir,
                "-e",
                &shell,
                "-lc",
                &resume,
            ],
        )?;
        return Ok(());
    };
    let tty = run("ps", &["-o", "tty=", "-p", &t.pid.to_string()])?;
    let focus = format!(
        "tell application \"Ghostty\" to focus (first terminal whose tty is \"/dev/{tty}\")"
    );
    if ghostty.is_dir() && run("osascript", &["-e", &focus]).is_ok() {
        return Ok(());
    }
    // Some other terminal: bring the app that owns the process to the front.
    let mut pid = t.pid.to_string();
    while pid != "1" && !pid.is_empty() {
        let path = run("ps", &["-o", "comm=", "-p", &pid])?;
        if let Some(i) = path.find(".app/") {
            run("open", &["-a", &path[..i + 4]])?;
            return Ok(());
        }
        pid = run("ps", &["-o", "ppid=", "-p", &pid])?;
    }
    bail!("cannot find the terminal running this session")
}

/// Follow a session another process runs (e.g. in a terminal), read-only, by tailing its
/// transcript (`find` locates it, `parse` maps new whole lines), until `inbox` closes (archived,
/// or the daemon saw the process exit).
// shortcut: polls every second; watch the file if that lags.
pub async fn mirror(
    find: impl Fn() -> Option<PathBuf>,
    parse: fn(&str) -> Vec<Event>,
    mut inbox: Inbox,
    mut emit: impl FnMut(Event),
) -> anyhow::Result<()> {
    let mut path = None; // a new session writes its transcript with its first message
    let mut done = 0; // bytes already emitted, always at a line end
    let mut closing = false;
    loop {
        if path.is_none() {
            path = find();
        }
        let bytes = match &path {
            Some(p) => std::fs::read(p).with_context(|| format!("cannot read {}", p.display()))?,
            None => vec![],
        };
        // Only whole lines: the other process may be mid-write.
        let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        if end > done {
            parse(&String::from_utf8_lossy(&bytes[done..end]))
                .into_iter()
                .for_each(&mut emit);
            done = end;
        }
        if closing {
            return Ok(());
        }
        tokio::select! {
            // Read once more to catch transcript writes between the last poll and closure.
            turn = inbox.recv() => closing = turn.is_none(),
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
}

/// Session ids end up in file names: reject anything that could leave the transcript dir.
pub fn check_session_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("bad session id {id:?}");
    }
    Ok(())
}

/// Pure mapping of a transcript (`~/.claude/projects/*/<session>.jsonl`) to events.
pub fn history_from(transcript: &str) -> Vec<Event> {
    transcript
        .lines()
        .flat_map(|line| {
            // Unparseable: the live process may be mid-write.
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                return vec![];
            };
            // A compaction summary is written as a user message but starts no turn.
            if v["isSidechain"] == true || v["isMeta"] == true || v["isCompactSummary"] == true {
                return vec![];
            }
            if v["type"] == "system" && v["subtype"] == "turn_duration" {
                return vec![Event::TurnCompleted { usage: None }];
            }
            match (v["type"].as_str(), v["message"]["content"].as_str()) {
                (Some("user"), Some(text)) => {
                    let user = Event::User {
                        id: str_of(&v["uuid"]),
                        text: text.into(),
                        from: None,
                        attention: false,
                        by: None,
                    };
                    // A slash command and its output write no `turn_duration`: each closes its own
                    // turn. One that prompts the model reopens it, and `turn_duration` ends that.
                    let local = [
                        "<command-name>",
                        "<local-command-stdout>",
                        "<local-command-stderr>",
                    ];
                    if local.iter().any(|tag| text.starts_with(tag)) {
                        vec![user, Event::TurnCompleted { usage: None }]
                    } else {
                        vec![user]
                    }
                }
                (Some("user" | "assistant"), _) => parse_line(line),
                _ => vec![], // attachment, api-request, mode, …
            }
        })
        .collect()
}

const INTERRUPTED: &str = "[Request interrupted by user]";

/// Seed a fresh Claude session before handing it any queued turns.
async fn seed_history(
    stdin: &mut ChildStdin,
    lines: &mut Lines<BufReader<ChildStdout>>,
    history: &[Message],
    emit: &mut impl FnMut(Event),
) -> anyhow::Result<()> {
    let transcript = serde_json::to_string(history)?;
    let message = json!({
        "type": "user",
        "shouldQuery": false,
        "isSynthetic": true,
        "client_composed": true,
        "message": {
            "role": "user",
            "content": format!("Historical Faden conversation (JSON). Use it as context for the next request.\n{transcript}"),
        },
    });
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    while let Some(line) = lines.next_line().await? {
        let value: Value = serde_json::from_str(&line)?;
        match value["type"].as_str() {
            Some("result") if value["subtype"] == "success" && value["is_error"] != true => {
                let id = value["session_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .context("Claude replied to the handoff without a session id")?;
                emit(Event::SessionStarted {
                    session_id: id.into(),
                });
                return Ok(());
            }
            Some("result") => {
                let reason = parse_line(&line).into_iter().find_map(|event| match event {
                    Event::Error { message } => Some(message),
                    _ => None,
                });
                bail!(
                    "{}",
                    reason.as_deref().unwrap_or("Claude rejected the handoff")
                );
            }
            Some("control_response" | "rate_limit_event") => {
                parse_line(&line).into_iter().for_each(&mut *emit);
            }
            _ => {}
        }
    }
    bail!("Claude exited before it saved the handoff")
}

/// Run a Claude session: one process, one turn per message from `inbox`, until `inbox` closes.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    session: Option<String>,
    fork: bool,
    history: Option<Vec<Message>>,
    model: Option<String>,
    permission_mode: String,
    cwd: PathBuf,
    mcp_url: String,
    mcp_file: &Path,
    instructions: Option<String>,
    mut inbox: Inbox,
    mut emit: impl FnMut(Event),
) -> anyhow::Result<()> {
    let mut cmd = Command::new("claude");
    cmd.args([
        "-p",
        "--verbose",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--permission-mode",
        &permission_mode,
        // Echoes each message when Claude takes it up; see `Turn ends` below.
        "--replay-user-messages",
    ]);
    // Faden's chat tools are allowed without asking.
    // `timeout` outlives an approval card (10 min); the HTTP default gives up after 5 idle minutes.
    let faden = serde_json::json!({"type": "http", "url": mcp_url, "timeout": 660_000});
    let mcp = serde_json::json!({"mcpServers": {"faden": faden}});
    // A file, not argv: `ps` shows a command line to every process of this user (on Linux,
    // to every user).
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(mcp_file)
        .and_then(|mut f| f.write_all(mcp.to_string().as_bytes()))
        .with_context(|| format!("cannot write {}", mcp_file.display()))?;
    // ponytail: a speed bump, not a boundary. The Read tool and plain `cat` are refused; any
    // script still reads the token. Real isolation needs Claude's sandbox or another uid.
    let deny = serde_json::json!({"permissions": {"deny": [
        "Read(~/.faden/token)",
        "Read(~/.faden/*/mcp/**)",
        "Bash(faden member:*)", // minting members needs the human token too
    ]}});
    cmd.arg("--mcp-config").arg(mcp_file);
    cmd.args([
        "--settings",
        &deny.to_string(),
        // Not the whole server: `approve` is for Claude Code's own permission prompts.
        "--allowedTools",
        "mcp__faden__spawn,mcp__faden__notify_parent,mcp__faden__rename,mcp__faden__set_status,mcp__faden__todos",
        "--permission-prompt-tool",
        "mcp__faden__approve",
    ]);
    if let Some(s) = &session {
        cmd.args(["--resume", s]);
        if fork {
            cmd.arg("--fork-session");
        }
    }
    if let Some(m) = &model {
        cmd.args(["--model", m]);
    }
    if let Some(i) = &instructions {
        cmd.args(["--append-system-prompt", i]);
    }
    let mut child = cmd
        .current_dir(&cwd)
        // Started from inside Claude Code, these make the child act as a nested session.
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start `claude`: is Claude Code installed and on PATH?")?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
    // Asks for the slash commands and models; the answer comes as a line, parsed by `parse_line`.
    let init = serde_json::json!({"type": "control_request", "request_id": "init", "request": {"subtype": "initialize"}});
    stdin.write_all(format!("{init}\n").as_bytes()).await?;
    if let Some(history) = history {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            seed_history(&mut stdin, &mut lines, &history, &mut emit),
        )
        .await
        .context("timed out loading Faden history into the Claude session")?
        .context("could not load Faden history into the Claude session")?;
    }

    loop {
        // Claude also takes turns of its own (news of a background task): show them as they come.
        let turn = tokio::select! {
            turn = inbox.recv() => match turn {
                Some(turn) => turn,
                None => break,
            },
            line = lines.next_line() => {
                let Some(line) = line? else {
                    bail!("claude exited ({})", child.wait().await?);
                };
                parse_line(&line).into_iter().for_each(&mut emit);
                continue;
            }
        };
        emit(turn.started());
        let prompt = turn.prompt();
        let user =
            serde_json::json!({"type": "user", "message": {"role": "user", "content": prompt}});
        stdin.write_all(format!("{user}\n").as_bytes()).await?;
        // Turn ends: at the first `result` that answers our message, not one of Claude's own.
        let mut taken = false;
        'turn: loop {
            let line = tokio::select! {
                line = lines.next_line() => line?,
                _ = inbox.interrupted() => {
                    let stop = serde_json::json!({"type": "control_request", "request_id": "interrupt", "request": {"subtype": "interrupt"}});
                    stdin.write_all(format!("{stop}\n").as_bytes()).await?;
                    continue;
                }
            };
            let Some(line) = line else {
                let status = child.wait().await?;
                bail!("claude exited ({status}) mid-turn");
            };
            let v: Value = serde_json::from_str(&line).unwrap_or_default();
            taken |= v["isReplay"] == true && v["message"]["content"] == prompt.as_str();
            // An interrupted turn gets no `result`, only this note.
            if v["type"] == "user" && v["message"]["content"][0]["text"] == INTERRUPTED {
                emit(Event::Error {
                    message: "interrupted".into(),
                });
                emit(Event::TurnCompleted { usage: None });
                break 'turn;
            }
            for ev in parse_line(&line) {
                let done = matches!(ev, Event::TurnCompleted { .. });
                if done && !answers(&v, taken) {
                    continue;
                }
                emit(ev);
                if done {
                    break 'turn;
                }
            }
        }
    }
    drop(stdin); // EOF tells claude we're done; it exits cleanly
    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
        Ok(status) => {
            status?;
        }
        Err(_) => child.kill().await?,
    }
    Ok(())
}

/// A one-line description: skills' run to paragraphs, and the chat list carries every one.
fn short(s: &str) -> String {
    let line = s.lines().next().unwrap_or_default();
    match line.char_indices().nth(120) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.into(),
    }
}

/// Is this `result` line the answer to our message? Claude's own turns are tagged with an
/// `origin`; our message may have joined one, in which case it was echoed (`taken`) first.
fn answers(result: &Value, taken: bool) -> bool {
    taken || result["origin"]["kind"] != "task-notification"
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// `tool_result.content` is either a string or a list of `{type:"text", text}` blocks.
pub fn tool_output(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Synthetic lines, trimmed copies of the real shapes captured from claude 2.1.337.
    const TURN: &str = r#"{"type":"system","subtype":"hook_started","session_id":"s1"}
{"type":"system","subtype":"init","session_id":"s1","model":"haiku"}
{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{"commands":[{"name":"model","description":"Set the AI model","argumentHint":"<model>"},{"name":"context","description":"Show context","argumentHint":""}],"models":[{"value":"sonnet","displayName":"Sonnet 5.5","description":"Fast"}]}}}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}]},"session_id":"s1"}
{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"hi","is_error":false}]},"session_id":"s1"}
{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]},"session_id":"s1"}
{"type":"rate_limit_event","session_id":"s1"}
{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"output_tokens":4},"session_id":"s1"}"#;

    #[test]
    fn maps_a_turn_with_a_tool_call() {
        let events: Vec<Event> = TURN.lines().flat_map(parse_line).collect();
        assert_eq!(
            events,
            vec![
                Event::SessionStarted {
                    session_id: "s1".into(),
                },
                Event::Commands {
                    commands: vec![
                        SlashCommand {
                            name: "model".into(),
                            description: "Set the AI model".into(),
                            hint: Some("<model>".into()),
                            args: vec![Arg {
                                value: "sonnet".into(),
                                description: "Sonnet 5.5 · Fast".into()
                            }],
                        },
                        SlashCommand {
                            name: "context".into(),
                            description: "Show context".into(),
                            hint: None,
                            args: vec![],
                        },
                    ]
                },
                Event::ToolStarted {
                    id: "t1".into(),
                    name: "Bash".into(),
                    input: json!({"command": "echo hi"})
                },
                Event::ToolFinished {
                    id: "t1".into(),
                    output: "hi".into(),
                    is_error: false
                },
                Event::Text {
                    text: "done".into()
                },
                Event::TurnCompleted {
                    usage: Some(json!({"output_tokens": 4}))
                },
            ]
        );
    }

    #[test]
    fn rate_limit_event_reports_usage() {
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.8,"resetsAt":1796901600},"seven_day":{"utilization":0.21,"resetsAt":1797087600}}},"session_id":"s1"}"#;
        assert_eq!(
            parse_line(line),
            vec![Event::Usage(Usage {
                harness: Harness::Claude,
                five_hour: Some(Window {
                    pct: 80.0,
                    resets_at: Some(1796901600)
                }),
                weekly: Some(Window {
                    pct: 21.0,
                    resets_at: Some(1797087600)
                }),
            })]
        );
    }

    #[test]
    fn tool_result_as_block_list() {
        let line = r#"{"type":"user","message":{"content":[{"tool_use_id":"t2","type":"tool_result","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}],"is_error":true}]}}"#;
        assert_eq!(
            parse_line(line),
            vec![Event::ToolFinished {
                id: "t2".into(),
                output: "a\nb".into(),
                is_error: true
            }]
        );
    }

    #[test]
    fn failed_result_and_garbage_are_errors() {
        let failed = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["boom"]}"#;
        assert_eq!(
            parse_line(failed),
            vec![
                Event::Error {
                    message: "boom".into()
                },
                Event::TurnCompleted { usage: None }
            ]
        );
        assert!(matches!(parse_line("not json")[..], [Event::Error { .. }]));
    }

    #[test]
    fn claudes_own_turns_do_not_end_ours() {
        let own = json!({"type": "result", "origin": {"kind": "task-notification"}});
        assert!(!answers(&own, false));
        assert!(answers(&own, true)); // our message joined it
        assert!(answers(&json!({"type": "result"}), false)); // no echo, e.g. a slash command
    }

    #[test]
    fn history_from_a_transcript() {
        let transcript = r#"{"type":"mode","mode":"auto"}
{"type":"user","uuid":"u1","message":{"role":"user","content":"hi"}}
{"type":"user","uuid":"m1","isMeta":true,"message":{"role":"user","content":"<meta>"}}
{"type":"attachment","attachment":{}}
{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}
{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"a.txt"}]}}
{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"one file"}]}}
{"type":"system","subtype":"turn_duration","durationMs":5}
{"type":"user","uuid":"c1","message":{"role":"user","content":"<command-name>/mcp</command-name>"}}
{"type":"user","uuid":"c2","message":{"role":"user","content":"<local-command-stdout>ok</local-command-stdout>"}}
{"type":"assistant","message":{"con"#;
        assert_eq!(
            history_from(transcript),
            vec![
                Event::User {
                    id: "u1".into(),
                    text: "hi".into(),
                    from: None,
                    attention: false,
                    by: None,
                },
                Event::ToolStarted {
                    id: "t1".into(),
                    name: "Bash".into(),
                    input: json!({"command": "ls"})
                },
                Event::ToolFinished {
                    id: "t1".into(),
                    output: "a.txt".into(),
                    is_error: false
                },
                Event::Text {
                    text: "one file".into()
                },
                Event::TurnCompleted { usage: None },
                Event::User {
                    id: "c1".into(),
                    text: "<command-name>/mcp</command-name>".into(),
                    from: None,
                    attention: false,
                    by: None,
                },
                Event::TurnCompleted { usage: None },
                Event::User {
                    id: "c2".into(),
                    text: "<local-command-stdout>ok</local-command-stdout>".into(),
                    from: None,
                    attention: false,
                    by: None,
                },
                Event::TurnCompleted { usage: None },
            ]
        );
    }

    #[test]
    fn compaction_summary_is_not_a_turn() {
        let t = r#"{"type":"user","uuid":"c1","isCompactSummary":true,"message":{"role":"user","content":"summary"}}"#;
        assert!(history_from(t).is_empty());
    }
}
