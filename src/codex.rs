//! Codex adapter: `codex app-server` speaks JSON-RPC 2.0 over stdio, one JSON object per line.
//!
//! Three kinds of messages arrive on stdout:
//! - responses to our requests: `{id, result}` or `{id, error}`;
//! - notifications: `{method, params}` without an id (the event stream);
//! - server requests: `{id, method, params}`, e.g. asking us to approve a command.

use crate::claude::{Terminal, check_session_id, tool_output};
use crate::daemon::Inbox;
use crate::event::{Event, SlashCommand, Usage, Window};
use crate::handoff::Message;
use crate::proto::Harness;
use anyhow::{Context, anyhow, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};

/// Item types shown as tool steps. Messages, reasoning and hooks are handled or skipped elsewhere.
const TOOL_ITEMS: [&str; 5] = [
    "commandExecution",
    "fileChange",
    "mcpToolCall",
    "dynamicToolCall",
    "webSearch",
];

/// Pure mapping of one notification. Anything we don't show yields nothing.
pub fn parse_notification(v: &Value) -> Vec<Event> {
    let p = &v["params"];
    let item = &p["item"];
    let kind = item["type"].as_str().unwrap_or_default();
    match v["method"].as_str() {
        Some("item/started") if TOOL_ITEMS.contains(&kind) => vec![Event::ToolStarted {
            id: str_of(&item["id"]),
            name: tool_name(item),
            input: tool_input(item),
        }],
        Some("item/completed") if kind == "agentMessage" => vec![Event::Text {
            text: str_of(&item["text"]),
        }],
        Some("item/completed") if TOOL_ITEMS.contains(&kind) => vec![Event::ToolFinished {
            id: str_of(&item["id"]),
            output: output_of(item),
            // webSearch items carry no status.
            is_error: item["status"].as_str().is_some_and(|s| s != "completed")
                || item["exitCode"].as_i64().unwrap_or(0) != 0,
        }],
        // Same contract as Claude: a turn always ends with TurnCompleted, a failed one after an Error.
        Some("turn/completed") => {
            let done = Event::TurnCompleted { usage: None };
            let error = p["turn"]["error"]["message"].as_str();
            match error.or((p["turn"]["status"] == "interrupted").then_some("interrupted")) {
                Some(message) => vec![
                    Event::Error {
                        message: message.into(),
                    },
                    done,
                ],
                None => vec![done],
            }
        }
        Some("account/rateLimits/updated") => usage(p),
        _ => vec![],
    }
}

/// Codex's `{rateLimits: {primary, secondary}}`: 5-hour and weekly windows, usedPercent 0-100.
fn usage(p: &Value) -> Vec<Event> {
    let window = |w: &Value| {
        Some(Window {
            pct: w["usedPercent"].as_f64()?,
            resets_at: w["resetsAt"].as_u64(),
        })
    };
    let r = &p["rateLimits"];
    let (five_hour, weekly) = (window(&r["primary"]), window(&r["secondary"]));
    match five_hour.is_some() || weekly.is_some() {
        true => vec![Event::Usage(Usage {
            harness: Harness::Codex,
            five_hour,
            weekly,
        })],
        false => vec![],
    }
}

fn tool_name(item: &Value) -> String {
    match item["type"].as_str() {
        Some("commandExecution") => "command".into(),
        Some("fileChange") => "file_change".into(),
        Some("webSearch") => "web_search".into(),
        Some("mcpToolCall") => format!("{}/{}", str_of(&item["server"]), str_of(&item["tool"])),
        _ => str_of(&item["tool"]),
    }
}

fn tool_input(item: &Value) -> Value {
    match item["type"].as_str() {
        // `commandActions` holds the command without the `/bin/zsh -lc` wrapper.
        Some("commandExecution") => json!({"command": item["commandActions"][0]["command"]}),
        Some("fileChange") => item["changes"].clone(),
        Some("webSearch") => json!({"query": item["query"]}),
        _ => item["arguments"].clone(),
    }
}

fn output_of(item: &Value) -> String {
    match item["type"].as_str() {
        Some("commandExecution") => str_of(&item["aggregatedOutput"]),
        Some("mcpToolCall") => match item["error"]["message"].as_str() {
            Some(message) => message.into(),
            None => tool_output(&item["result"]["content"]),
        },
        Some("dynamicToolCall") => tool_output(&item["contentItems"]),
        Some("webSearch") => str_of(&item["query"]),
        Some("fileChange") => item["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| format!("{} {}", str_of(&c["kind"]["type"]), str_of(&c["path"])))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// The rollout of an existing thread, as events: what a resumed chat starts with.
pub fn history(thread_id: &str) -> anyhow::Result<Vec<Event>> {
    Ok(history_from(&std::fs::read_to_string(rollout(thread_id)?)?))
}

/// `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<thread>.jsonl`.
pub fn rollout(thread_id: &str) -> anyhow::Result<PathBuf> {
    check_session_id(thread_id)?;
    let sessions = std::env::home_dir()
        .context("no home dir")?
        .join(".codex/sessions");
    find_rollout(&sessions, &format!("-{thread_id}.jsonl"))
        .with_context(|| format!("no rollout for session {thread_id}"))
}

/// A Codex TUI in a terminal here. Its thread runs in a shared app-server, so the process says
/// nothing of the thread: pair it by cwd with the newest `codex-tui` thread in Codex's state
/// database (read-only, via the sqlite3 CLI as Conductor's is). The ChatGPT app's threads are not
/// mirrored: its app-server outlives its windows, so nothing tells an open thread from a closed one.
// shortcut: two TUIs in one folder can't be told apart (nor a `codex resume` of a thread another
// app created): both are skipped. Match by the TUI's open files if Codex ever exposes them.
pub fn terminals() -> Vec<Terminal> {
    let Some(db) = std::env::home_dir()
        .map(|h| h.join(".codex/state_5.sqlite"))
        .filter(|db| db.is_file())
    else {
        return vec![];
    };
    let mut procs = tuis(&output("ps", &["-axo", "pid=,tty=,etime=,command="]));
    if procs.is_empty() {
        return vec![];
    }
    let pids: Vec<_> = procs.iter().map(|p| p.pid.to_string()).collect();
    let lsof = output("lsof", &["-a", "-d", "cwd", "-Fn", "-p", &pids.join(",")]);
    let cwds = cwds(&lsof);
    for p in &mut procs {
        p.cwd = cwds.get(&p.pid).cloned().unwrap_or_default();
    }
    let query = "select id, cwd, coalesce(nullif(name, ''), title) as name, updated_at as updated \
        from threads where originator = 'codex-tui' and archived = 0 order by updated_at desc";
    let db = db.to_string_lossy();
    let threads = output("sqlite3", &["-readonly", "-json", &db, query]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    pair(&procs, &threads, now)
}

fn output(cmd: &str, args: &[&str]) -> String {
    std::process::Command::new(cmd)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

struct Tui {
    pid: u32,
    /// Seconds since it started.
    age: u64,
    cwd: PathBuf,
}

/// `ps -axo pid=,tty=,etime=,command=`: the `codex` processes with a terminal that aren't a
/// subcommand (`exec`, the app-server, …), which a human doesn't type into.
// shortcut: a prompt that is the word `exec` hides its TUI; parse codex's flags if it matters.
fn tuis(ps: &str) -> Vec<Tui> {
    const SUBCOMMANDS: [&str; 5] = ["exec", "app-server", "exec-server", "mcp-server", "review"];
    ps.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let (pid, tty, etime) = (f.next()?, f.next()?, f.next()?);
            let exe = f.next()?;
            let tui = tty != "??"
                && exe.rsplit('/').next() == Some("codex")
                && !f.any(|a| SUBCOMMANDS.contains(&a));
            tui.then_some(())?;
            Some(Tui {
                pid: pid.parse().ok()?,
                age: age(etime)?,
                cwd: PathBuf::new(),
            })
        })
        .collect()
}

/// `ps` etime: `[[dd-]hh:]mm:ss`.
fn age(etime: &str) -> Option<u64> {
    let (days, rest) = etime.split_once('-').unwrap_or(("0", etime));
    let secs = rest
        .split(':')
        .try_fold(0, |t, n| Some(t * 60 + n.parse::<u64>().ok()?))?;
    Some(days.parse::<u64>().ok()? * 86400 + secs)
}

/// `lsof -Fn` output: `p<pid>` then `n<path>` lines.
fn cwds(lsof: &str) -> std::collections::HashMap<u32, PathBuf> {
    let mut pid = 0;
    let mut out = std::collections::HashMap::new();
    for line in lsof.lines() {
        match line.split_at_checked(1) {
            Some(("p", n)) => pid = n.parse().unwrap_or(0),
            Some(("n", path)) => {
                out.insert(pid, PathBuf::from(path));
            }
            _ => {}
        }
    }
    out
}

/// Each TUI that is alone in its folder, with that folder's newest thread touched since the TUI
/// started (a few seconds of slack: `etime` and `updated_at` are whole seconds).
fn pair(procs: &[Tui], threads_json: &str, now: u64) -> Vec<Terminal> {
    let threads: Vec<Value> = serde_json::from_str(threads_json).unwrap_or_default();
    procs
        .iter()
        .filter(|p| procs.iter().filter(|q| q.cwd == p.cwd).count() == 1)
        .filter_map(|p| {
            let t = threads.iter().find(|t| {
                t["cwd"].as_str().map(Path::new) == Some(&p.cwd)
                    && t["updated"].as_u64().unwrap_or(0) + 3 >= now.saturating_sub(p.age)
            })?;
            let session = t["id"].as_str()?;
            check_session_id(session).ok()?; // ids end up in file names
            Some(Terminal {
                harness: Harness::Codex,
                session: session.into(),
                cwd: p.cwd.clone(),
                name: str_of(&t["name"]),
                pid: p.pid,
                conductor: false,
                parent: None,
                busy: false,
                waiting: false,
                status: None,
            })
        })
        .collect()
}

/// Rollouts live in `YYYY/MM/DD/` below `dir`.
fn find_rollout(dir: &Path, suffix: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let path = entry.path();
        if path.is_dir() {
            find_rollout(&path, suffix)
        } else {
            let name = entry.file_name();
            name.to_str()?.ends_with(suffix).then_some(path)
        }
    })
}

/// Pure mapping of a rollout. Only `item_completed` lines are read: they are the thread's items,
/// like the live stream. `response_item` lines repeat them as raw model traffic.
// ponytail: paginated history only (all rollouts since codex 0.171); older formats load empty.
pub fn history_from(rollout: &str) -> Vec<Event> {
    rollout
        .lines()
        .flat_map(|line| {
            // Unparseable: the live process may be mid-write.
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                return vec![];
            };
            if v["type"] != "event_msg" {
                return vec![];
            }
            // The end of a turn; an interrupted one ends with `turn_aborted`.
            if matches!(
                v["payload"]["type"].as_str(),
                Some("task_complete" | "turn_aborted")
            ) {
                return vec![Event::TurnCompleted { usage: None }];
            }
            if v["payload"]["type"] != "item_completed" {
                return vec![];
            }
            let item = &v["payload"]["item"];
            let text = || tool_output(&item["content"]);
            match item["type"].as_str() {
                Some("UserMessage") => vec![Event::User {
                    id: item["client_id"]
                        .as_str()
                        .map_or_else(|| str_of(&item["id"]), Into::into),
                    text: text(),
                    from: None,
                    attention: false,
                    by: None,
                }],
                Some("AgentMessage") => vec![Event::Text { text: text() }],
                _ => {
                    let item = live_item(item);
                    ["item/started", "item/completed"]
                        .iter()
                        .flat_map(|m| {
                            parse_notification(&json!({"method": m, "params": {"item": item}}))
                        })
                        .collect()
                }
            }
        })
        .collect()
}

/// A rollout's tool item in the app-server's shape. Anything else comes back as `null`.
fn live_item(item: &Value) -> Value {
    let id = &item["id"];
    match item["type"].as_str() {
        Some("CommandExecution") => json!({
            "type": "commandExecution",
            "id": id,
            // `command` is `[shell, "-lc", script]`.
            "commandActions": [{"command": item["command"].as_array().and_then(|c| c.last())}],
            "aggregatedOutput": item["aggregated_output"],
            "exitCode": item["exit_code"],
            "status": item["status"],
        }),
        Some("FileChange") => {
            let changes: Vec<Value> = item["changes"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(path, c)| {
                    // Added and deleted files carry `content` instead of a diff.
                    let diff = c.get("unified_diff").unwrap_or(&c["content"]);
                    json!({"path": path, "kind": {"type": c["type"]}, "diff": diff})
                })
                .collect();
            json!({"type": "fileChange", "id": id, "changes": changes, "status": item["status"]})
        }
        // Same field names as live, only the type is cased differently.
        Some("McpToolCall") => {
            let mut item = item.clone();
            item["type"] = "mcpToolCall".into();
            item
        }
        Some("Extension") if item["kind"] == "web.search" => {
            json!({"type": "webSearch", "id": id, "query": item["query"]})
        }
        _ => Value::Null,
    }
}

/// What to show on the approval card for a server request; `None` if it isn't an approval.
fn approval(method: &str, params: &Value) -> Option<(&'static str, Value)> {
    let tool = match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => "command",
        "item/fileChange/requestApproval" | "applyPatchApproval" => "file_change",
        "item/permissions/requestApproval" => "permissions",
        _ => return None,
    };
    // The params minus the bookkeeping: command, cwd, reason, requested permissions, …
    let mut input = params.clone();
    if let Some(o) = input.as_object_mut() {
        for key in [
            "threadId",
            "turnId",
            "itemId",
            "startedAtMs",
            "conversationId",
            "callId",
            // Choices Faden doesn't offer, and a second copy of `command`.
            "availableDecisions",
            "proposedExecpolicyAmendment",
            "proposedNetworkPolicyAmendments",
            "commandActions",
        ] {
            o.remove(key);
        }
        o.retain(|_, v| !v.is_null());
    }
    Some((tool, input))
}

/// The response `result` for an approval request. "Allow" is always for this one time only.
fn answer(method: &str, params: &Value, allow: bool) -> Value {
    match method {
        // Grant what was asked for, or nothing.
        "item/permissions/requestApproval" => {
            let granted = if allow {
                params["permissions"].clone()
            } else {
                json!({})
            };
            json!({"permissions": granted, "scope": "turn"})
        }
        "execCommandApproval" | "applyPatchApproval" => match allow {
            true => json!({"decision": "approved"}),
            false => json!({"decision": {"denied": {"rejection": "denied by the user in Faden"}}}),
        },
        _ => json!({"decision": if allow { "accept" } else { "decline" }}),
    }
}

/// A minimal JSON-RPC client over the child's stdio.
struct Rpc {
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    /// The last `fileChange` item: its approval request doesn't say which files.
    file_change: Value,
}

impl Rpc {
    async fn send(&mut self, msg: Value) -> anyhow::Result<()> {
        self.stdin.write_all(format!("{msg}\n").as_bytes()).await?;
        Ok(())
    }

    /// Next response or notification. Server requests are answered on the way: approvals by the
    /// human, anything else declined.
    // ponytail: notifications wait in the pipe while a card is open.
    async fn next<F: Future<Output = bool>>(
        &mut self,
        emit: &mut impl FnMut(Event),
        ask: &impl Fn(String, Value) -> F,
    ) -> anyhow::Result<Value> {
        loop {
            let line = self.lines.next_line().await?;
            let line =
                line.ok_or_else(|| anyhow!("codex app-server exited before the turn finished"))?;
            let v: Value = serde_json::from_str(&line).context("bad json from codex app-server")?;
            if v.get("id").is_some() && v.get("method").is_some() {
                let method = v["method"].as_str().unwrap_or_default();
                let reply = match approval(method, &v["params"]) {
                    Some((tool, mut input)) => {
                        if tool == "file_change" && v["params"]["itemId"] == self.file_change["id"]
                        {
                            input["changes"] = self.file_change["changes"].clone();
                        }
                        let allow = ask(tool.into(), input).await;
                        json!({"id": v["id"], "result": answer(method, &v["params"], allow)})
                    }
                    None => {
                        // Decline so the turn can't hang waiting for us.
                        emit(Event::Error {
                            message: format!("declined {method} (not supported by Faden)"),
                        });
                        let err = json!({"code": -32601, "message": "faden: not supported"});
                        json!({"id": v["id"], "error": err})
                    }
                };
                self.send(reply).await?;
                continue;
            }
            if v["params"]["item"]["type"] == "fileChange" {
                self.file_change = v["params"]["item"].clone();
            }
            return Ok(v);
        }
    }

    /// Send a request and wait for its response, emitting notifications that arrive meanwhile.
    async fn call<F: Future<Output = bool>>(
        &mut self,
        method: &str,
        params: Value,
        emit: &mut impl FnMut(Event),
        ask: &impl Fn(String, Value) -> F,
    ) -> anyhow::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id": id, "method": method, "params": params}))
            .await?;
        loop {
            let v = self.next(emit, ask).await?;
            if v["id"] == id {
                if let Some(e) = v.get("error") {
                    bail!(
                        "{method} failed: {}",
                        e["message"].as_str().unwrap_or("unknown error")
                    );
                }
                return Ok(v["result"].clone());
            }
            parse_notification(&v).into_iter().for_each(&mut *emit);
        }
    }
}

// Match a local terminal session running with the daemon user's permissions.
const SANDBOX: &str = "danger-full-access";
const APPROVAL: &str = "never";

/// Run a Codex session: one app-server, one thread, one turn per message from `inbox`.
#[allow(clippy::too_many_arguments)]
pub async fn run<F: Future<Output = bool>>(
    session: Option<String>,
    fork: bool,
    history: Vec<Message>,
    model: Option<String>,
    cwd: PathBuf,
    mcp_url: String,
    instructions: Option<String>,
    mut inbox: Inbox,
    mut emit: impl FnMut(Event),
    ask: impl Fn(String, Value) -> F,
) -> anyhow::Result<()> {
    let mut child = Command::new("codex")
        .arg("app-server")
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start `codex`: is Codex installed and on PATH?")?;
    let mut rpc = Rpc {
        stdin: child.stdin.take().expect("piped"),
        lines: BufReader::new(child.stdout.take().expect("piped")).lines(),
        next_id: 0,
        file_change: Value::Null,
    };
    let emit = &mut emit;
    let ask = &ask;

    let client = json!({"name": "faden", "version": env!("CARGO_PKG_VERSION")});
    rpc.call("initialize", json!({"clientInfo": client}), emit, ask)
        .await?;
    rpc.send(json!({"method": "initialized"})).await?;
    // Best effort: a value now, without waiting for `account/rateLimits/updated`.
    if let Ok(r) = rpc
        .call("account/rateLimits/read", Value::Null, emit, ask)
        .await
    {
        usage(&r).into_iter().for_each(&mut *emit);
    }

    let config = json!({"mcp_servers": {"faden": {"url": mcp_url}}});
    let thread = match &session {
        Some(id) if fork => {
            rpc.call(
                "thread/fork",
                json!({"threadId": id, "cwd": cwd, "model": model, "sandbox": SANDBOX, "approvalPolicy": APPROVAL, "config": config, "developerInstructions": instructions, "excludeTurns": true}),
                emit,
                ask,
            )
            .await?
        }
        Some(id) => {
            rpc.call(
                "thread/resume",
                json!({"threadId": id, "model": model, "sandbox": SANDBOX, "approvalPolicy": APPROVAL, "config": config, "developerInstructions": instructions}),
                emit,
                ask,
            )
            .await?
        }
        None => {
            rpc.call("thread/start", json!({"cwd": cwd, "model": model, "sandbox": SANDBOX, "approvalPolicy": APPROVAL, "config": config, "developerInstructions": instructions}), emit, ask)
                .await?
        }
    };
    let thread_id = str_of(&thread["thread"]["id"]);
    anyhow::ensure!(!thread_id.is_empty(), "Codex returned no thread id");
    if !history.is_empty() {
        let items: Vec<_> = history
            .into_iter()
            .map(|message| match message {
                Message::User(text) => {
                    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
                }
                Message::Assistant(text) => {
                    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
                }
            })
            .collect();
        rpc.call(
            "thread/inject_items",
            json!({"threadId": thread_id, "items": items}),
            emit,
            ask,
        )
        .await
        .context("could not load Faden history into the Codex thread")?;
    }
    emit(Event::SessionStarted {
        session_id: thread_id.clone(),
    });
    emit(Event::Commands {
        commands: vec![SlashCommand {
            name: "compact".into(),
            description: "Summarize the conversation to free context".into(),
            hint: None,
            args: vec![],
        }],
    });

    while let Some(turn) = inbox.recv().await {
        emit(turn.started());
        // Compaction has no turn/start; it runs as a turn of its own, ending in turn/completed.
        let compact = turn.prompt().trim() == "/compact";
        let (method, params) = if compact {
            ("thread/compact/start", json!({"threadId": thread_id}))
        } else {
            let input = json!([{"type": "text", "text": turn.prompt()}]);
            ("turn/start", json!({"threadId": thread_id, "input": input}))
        };
        let started = rpc.call(method, params, emit, ask).await?;
        let mut turn_id = started["turn"]["id"].clone(); // compaction answers {}: its id comes with turn/started

        // Usage arrives in its own notification just before turn/completed.
        let mut usage = None;
        'turn: loop {
            // Biased: an approval the interrupt just denied is answered before the turn is stopped.
            let v = tokio::select! {
                biased;
                v = rpc.next(emit, ask) => v?,
                _ = inbox.interrupted() => {
                    rpc.next_id += 1;
                    let params = json!({"threadId": thread_id, "turnId": turn_id});
                    rpc.send(json!({"id": rpc.next_id, "method": "turn/interrupt", "params": params}))
                        .await?;
                    continue;
                }
            };
            if v["method"] == "turn/started" && turn_id.is_null() {
                turn_id = v["params"]["turn"]["id"].clone();
            }
            if v["method"] == "thread/tokenUsage/updated" {
                usage = Some(v["params"]["tokenUsage"]["last"].clone());
            }
            for ev in parse_notification(&v) {
                if let Event::TurnCompleted { .. } = ev {
                    emit(Event::TurnCompleted {
                        usage: usage.take(),
                    });
                    break 'turn;
                }
                emit(ev);
            }
        }
    }
    Ok(()) // dropping `child` kills the app-server
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic notifications, trimmed copies of the real shapes captured from codex 0.175.
    const TURN: &str = r#"{"method":"hook/started","params":{"run":{"id":"session-start:1"}}}
{"method":"turn/started","params":{"turn":{"id":"turn1","status":"inProgress"}}}
{"method":"item/completed","params":{"item":{"type":"userMessage","id":"u1","content":[{"type":"text","text":"run echo hi"}]}}}
{"method":"item/started","params":{"item":{"type":"agentMessage","id":"m1","text":"","phase":"commentary"}}}
{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","text":"I'll run it.","phase":"commentary"}}}
{"method":"item/started","params":{"item":{"type":"commandExecution","id":"exec-1","command":"/bin/zsh -lc 'echo hi'","commandActions":[{"type":"unknown","command":"echo hi"}],"status":"inProgress","aggregatedOutput":null,"exitCode":null}}}
{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"exec-1","command":"/bin/zsh -lc 'echo hi'","commandActions":[{"type":"unknown","command":"echo hi"}],"status":"completed","aggregatedOutput":"hi\n","exitCode":0}}}
{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m2","text":"done","phase":"final_answer"}}}
{"method":"turn/completed","params":{"turn":{"id":"turn1","status":"completed","error":null}}}"#;

    #[test]
    fn maps_a_turn_with_a_command() {
        let events: Vec<Event> = TURN
            .lines()
            .flat_map(|l| parse_notification(&serde_json::from_str(l).unwrap()))
            .collect();
        assert_eq!(
            events,
            vec![
                Event::Text {
                    text: "I'll run it.".into()
                },
                Event::ToolStarted {
                    id: "exec-1".into(),
                    name: "command".into(),
                    input: json!({"command": "echo hi"}),
                },
                Event::ToolFinished {
                    id: "exec-1".into(),
                    output: "hi\n".into(),
                    is_error: false
                },
                Event::Text {
                    text: "done".into()
                },
                Event::TurnCompleted { usage: None },
            ]
        );
    }

    #[test]
    fn rate_limits_notification_reports_usage() {
        let v = json!({"method":"account/rateLimits/updated","params":{"rateLimits":{
            "primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":100},
            "secondary":{"usedPercent":40,"windowDurationMins":10080,"resetsAt":200}}}});
        let w = |pct, at| {
            Some(Window {
                pct,
                resets_at: Some(at),
            })
        };
        assert_eq!(
            parse_notification(&v),
            vec![Event::Usage(Usage {
                harness: Harness::Codex,
                five_hour: w(12.0, 100),
                weekly: w(40.0, 200),
            })]
        );
    }

    #[test]
    fn interrupted_turn_says_so() {
        let v = json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"interrupted","error":null}}});
        let stop = Event::Error {
            message: "interrupted".into(),
        };
        assert_eq!(
            parse_notification(&v),
            vec![stop, Event::TurnCompleted { usage: None }]
        );
    }

    fn finished(item: Value) -> (String, bool) {
        let v = json!({"method": "item/completed", "params": {"item": item}});
        match parse_notification(&v).pop() {
            Some(Event::ToolFinished {
                output, is_error, ..
            }) => (output, is_error),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mcp_tool_output() {
        let ok = json!({"type": "mcpToolCall", "id": "m", "status": "completed", "error": null,
            "result": {"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}});
        assert_eq!(finished(ok), ("a\nb".into(), false));
        let failed = json!({"type": "mcpToolCall", "id": "m", "status": "failed", "result": null,
            "error": {"message": "timeout"}});
        assert_eq!(finished(failed), ("timeout".into(), true));
    }

    #[test]
    fn file_change_output() {
        let item = json!({"type": "fileChange", "id": "f", "status": "completed", "changes": [
            {"path": "a.rs", "kind": {"type": "add"}, "diff": ""},
            {"path": "b.rs", "kind": {"type": "update"}, "diff": ""}]});
        assert_eq!(finished(item), ("add a.rs\nupdate b.rs".into(), false));
    }

    #[test]
    fn web_search_output() {
        let item = json!({"type": "webSearch", "id": "w", "query": "rust"});
        assert_eq!(finished(item), ("rust".into(), false));
    }

    #[test]
    fn dynamic_tool_output() {
        let item = json!({"type": "dynamicToolCall", "id": "d", "status": "completed",
            "contentItems": [{"type": "inputText", "text": "ok"}]});
        assert_eq!(finished(item), ("ok".into(), false));
    }

    #[test]
    fn history_from_a_rollout() {
        let rollout = r#"{"type":"session_meta","payload":{"id":"s1"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>"}]}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"i1","client_id":null,"content":[{"type":"text","text":"hi"}]}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"Reasoning","id":"r1"}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c1","command":["/bin/zsh","-lc","ls"],"aggregated_output":"a.txt","exit_code":0,"status":"completed"}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","id":"f1","changes":{"a.txt":{"type":"update","unified_diff":"@@"}},"status":"completed"}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"McpToolCall","id":"m1","server":"s","tool":"t","arguments":{},"result":{"content":[{"type":"text","text":"r"}]},"status":"completed"}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"Extension","kind":"web.search","id":"w1","query":"q"}}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"a1","content":[{"type":"Text","text":"one file"}]}}}
{"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1"}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"one file"}]}}
{"type":"event_msg","payload":{"type":"item_comp"#;
        let started = |id: &str, name: &str, input: Value| Event::ToolStarted {
            id: id.into(),
            name: name.into(),
            input,
        };
        let done = |id: &str, output: &str| Event::ToolFinished {
            id: id.into(),
            output: output.into(),
            is_error: false,
        };
        assert_eq!(
            history_from(rollout),
            vec![
                Event::User {
                    id: "i1".into(),
                    text: "hi".into(),
                    from: None,
                    attention: false,
                    by: None,
                },
                started("c1", "command", json!({"command": "ls"})),
                done("c1", "a.txt"),
                started(
                    "f1",
                    "file_change",
                    json!([{"path": "a.txt", "kind": {"type": "update"}, "diff": "@@"}])
                ),
                done("f1", "update a.txt"),
                started("m1", "s/t", json!({})),
                done("m1", "r"),
                started("w1", "web_search", json!({"query": "q"})),
                done("w1", "q"),
                Event::Text {
                    text: "one file".into()
                },
                Event::TurnCompleted { usage: None },
            ]
        );
    }

    #[test]
    fn finds_terminal_tuis_and_pairs_them_with_threads() {
        let ps = "  10 ttys006   01:05 codex -C /w/a hello
  11 ??       05:00 /x/codex app-server --listen unix://
  12 ttys007   00:09 codex exec hi
  13 ttys008   00:10 /opt/bin/codex
  14 ttys009   00:30 node /x/codex.js
  15 ttys010   00:30 codex
  16 ttys011   00:30 codex";
        let mut procs = tuis(ps);
        assert_eq!(
            procs.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [10, 13, 15, 16]
        );
        assert_eq!(age("1-00:00:10"), Some(86410));
        let c = cwds("p10\nfcwd\nn/w/a\np13\nfcwd\nn/w/b\np15\nfcwd\nn/w/c\np16\nfcwd\nn/w/c\n");
        for p in &mut procs {
            p.cwd = c[&p.pid].clone();
        }
        let threads = r#"[{"id":"t-new","cwd":"/w/a","name":"Fix","updated":990},
            {"id":"t-old","cwd":"/w/b","name":"Old","updated":100},
            {"id":"t-c","cwd":"/w/c","name":"C","updated":995}]"#;
        let t = pair(&procs, threads, 1000);
        // /w/b's thread predates its TUI; /w/c has two TUIs.
        assert_eq!(t.len(), 1);
        assert_eq!(
            (t[0].session.as_str(), t[0].pid, t[0].name.as_str()),
            ("t-new", 10, "Fix")
        );
        assert_eq!(age("02:03"), Some(123));
    }

    #[test]
    fn approval_requests_and_answers() {
        let method = "item/commandExecution/requestApproval";
        let params = json!({"threadId":"t","turnId":"u","itemId":"i","startedAtMs":1,
            "command":"rm x","reason":null});
        assert_eq!(
            approval(method, &params),
            Some(("command", json!({"command": "rm x"})))
        );
        assert_eq!(approval("item/tool/call", &params), None);
        assert_eq!(answer(method, &params, true), json!({"decision": "accept"}));
        assert_eq!(
            answer(method, &params, false),
            json!({"decision": "decline"})
        );
        assert_eq!(
            answer("execCommandApproval", &params, true),
            json!({"decision": "approved"})
        );
        let perms = json!({"permissions": {"network": {"enabled": true}}});
        let method = "item/permissions/requestApproval";
        assert_eq!(
            answer(method, &perms, true)["permissions"],
            perms["permissions"]
        );
        assert_eq!(answer(method, &perms, false)["permissions"], json!({}));
    }

    #[test]
    fn failing_command_and_failed_turn() {
        let cmd = json!({"method":"item/completed","params":{"item":{"type":"commandExecution","id":"e","commandActions":[],"status":"completed","aggregatedOutput":"nope","exitCode":1}}});
        assert!(matches!(
            parse_notification(&cmd)[..],
            [Event::ToolFinished { is_error: true, .. }]
        ));

        let turn = json!({"method":"turn/completed","params":{"turn":{"status":"failed","error":{"message":"model not supported"}}}});
        assert_eq!(
            parse_notification(&turn),
            vec![
                Event::Error {
                    message: "model not supported".into()
                },
                Event::TurnCompleted { usage: None },
            ]
        );
    }
}
