//! Codex adapter: `codex app-server` speaks JSON-RPC 2.0 over stdio, one JSON object per line.
//!
//! Three kinds of messages arrive on stdout:
//! - responses to our requests: `{id, result}` or `{id, error}`;
//! - notifications: `{method, params}` without an id (the event stream);
//! - server requests: `{id, method, params}`, e.g. asking us to approve a command.

use crate::claude::tool_output;
use crate::event::Event;
use crate::proto::Turn;
use anyhow::{Context, anyhow, bail};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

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
            match p["turn"]["error"]["message"].as_str() {
                Some(message) => vec![
                    Event::Error {
                        message: message.into(),
                    },
                    done,
                ],
                None => vec![done],
            }
        }
        _ => vec![],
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

/// A minimal JSON-RPC client over the child's stdio.
struct Rpc {
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Rpc {
    async fn send(&mut self, msg: Value) -> anyhow::Result<()> {
        self.stdin.write_all(format!("{msg}\n").as_bytes()).await?;
        Ok(())
    }

    /// Next response or notification. Server requests are declined on the spot.
    async fn next(&mut self, emit: &mut impl FnMut(Event)) -> anyhow::Result<Value> {
        loop {
            let line = self.lines.next_line().await?;
            let line =
                line.ok_or_else(|| anyhow!("codex app-server exited before the turn finished"))?;
            let v: Value = serde_json::from_str(&line).context("bad json from codex app-server")?;
            if v.get("id").is_some() && v.get("method").is_some() {
                // ponytail: no approval UI yet; decline so the turn can't hang waiting for us.
                emit(Event::Error {
                    message: format!("declined {} (Faden has no approval UI yet)", v["method"]),
                });
                let err = json!({"code": -32601, "message": "faden: approvals not supported yet"});
                self.send(json!({"id": v["id"], "error": err})).await?;
                continue;
            }
            return Ok(v);
        }
    }

    /// Send a request and wait for its response, emitting notifications that arrive meanwhile.
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        emit: &mut impl FnMut(Event),
    ) -> anyhow::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id": id, "method": method, "params": params}))
            .await?;
        loop {
            let v = self.next(emit).await?;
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

/// Run a Codex session: one app-server, one thread, one turn per message from `inbox`.
// ponytail: fixed for now; Faden's permission_mode is Claude-only until it maps onto these.
const SANDBOX: &str = "workspace-write";
const APPROVAL: &str = "on-request";

pub async fn run(
    session: Option<String>,
    model: Option<String>,
    cwd: PathBuf,
    mcp_url: String,
    mut inbox: mpsc::Receiver<Turn>,
    mut emit: impl FnMut(Event),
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
    };
    let emit = &mut emit;

    let client = json!({"name": "faden", "version": env!("CARGO_PKG_VERSION")});
    rpc.call("initialize", json!({"clientInfo": client}), emit)
        .await?;
    rpc.send(json!({"method": "initialized"})).await?;

    let config = json!({"mcp_servers": {"faden": {"url": mcp_url}}});
    let thread = match &session {
        Some(id) => {
            rpc.call(
                "thread/resume",
                json!({"threadId": id, "model": model, "sandbox": SANDBOX, "approvalPolicy": APPROVAL, "config": config}),
                emit,
            )
            .await?
        }
        None => {
            rpc.call("thread/start", json!({"cwd": cwd, "model": model, "sandbox": SANDBOX, "approvalPolicy": APPROVAL, "config": config}), emit)
                .await?
        }
    };
    let thread_id = str_of(&thread["thread"]["id"]);
    emit(Event::SessionStarted {
        session_id: thread_id.clone(),
    });

    while let Some(turn) = inbox.recv().await {
        emit(Event::User {
            id: turn.id,
            text: turn.text.clone(),
        });
        let input = json!([{"type": "text", "text": turn.text}]);
        rpc.call(
            "turn/start",
            json!({"threadId": thread_id, "input": input}),
            emit,
        )
        .await?;

        // Usage arrives in its own notification just before turn/completed.
        let mut usage = None;
        'turn: loop {
            let v = rpc.next(emit).await?;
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
