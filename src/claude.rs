//! Claude Code adapter: one line of `claude -p --output-format stream-json --verbose` in, events out.

use crate::event::Event;
use crate::proto::Turn;
use anyhow::{Context, bail};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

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
        _ => vec![],
    }
}

/// Run a Claude session: one process, one turn per message from `inbox`, until `inbox` closes.
pub async fn run(
    session: Option<String>,
    model: Option<String>,
    cwd: PathBuf,
    mut inbox: mpsc::Receiver<Turn>,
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
    ]);
    if let Some(s) = &session {
        cmd.args(["--resume", s]);
    }
    if let Some(m) = &model {
        cmd.args(["--model", m]);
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

    while let Some(turn) = inbox.recv().await {
        emit(Event::User {
            id: turn.id,
            text: turn.text.clone(),
        });
        let user =
            serde_json::json!({"type": "user", "message": {"role": "user", "content": turn.text}});
        stdin.write_all(format!("{user}\n").as_bytes()).await?;
        'turn: loop {
            let Some(line) = lines.next_line().await? else {
                let status = child.wait().await?;
                bail!("claude exited ({status}) mid-turn");
            };
            for ev in parse_line(&line) {
                let done = matches!(ev, Event::TurnCompleted { .. });
                emit(ev);
                if done {
                    break 'turn;
                }
            }
        }
    }
    drop(stdin); // EOF tells claude we're done; it exits cleanly
    child.wait().await?;
    Ok(())
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// `tool_result.content` is either a string or a list of `{type:"text", text}` blocks.
fn tool_output(c: &Value) -> String {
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
                    session_id: "s1".into()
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
}
