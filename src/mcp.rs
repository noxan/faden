//! Faden's tools for agents, as a minimal MCP server (JSON-RPC over HTTP POST, JSON replies).
//! Every chat's harness is started with `http://127.0.0.1:<port>/mcp/<chat>?token=…`, where the
//! token is that chat's own: it acts as that chat only, and never opens the human's WebSocket API.

use crate::daemon::{
    Daemon, StatusUpdate, chat_token_ok, notify_parent, request_approval, set_name, set_status,
    set_todos, spawn_subagent,
};
use crate::proto::Harness;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub struct Auth {
    token: String,
}

pub async fn handle(
    State(d): State<Daemon>,
    Path(chat): Path<String>,
    Query(auth): Query<Auth>,
    Json(req): Json<Value>,
) -> Response {
    if !chat_token_ok(&d, &chat, &auth.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(id) = req.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response(); // a notification, e.g. initialized
    };
    let params = &req["params"];
    let result = match req["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "faden", "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" if params["name"] == "approve" => {
            approve(&d, &chat, &params["arguments"]).await
        }
        "tools/call" => call(&d, &chat, &params["name"], &params["arguments"]),
        other => {
            let error = json!({"code": -32601, "message": format!("unknown method {other}")});
            return Json(json!({"jsonrpc": "2.0", "id": id, "error": error})).into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn tools() -> Value {
    json!([
        {
            "name": "approve",
            "description": "Claude Code's permission prompt tool: asks the human. Not for agents to call.",
            "inputSchema": {
                "type": "object",
                "properties": {"tool_name": {"type": "string"}, "input": {"type": "object"}},
                "required": ["tool_name", "input"]
            }
        },
        {
            "name": "spawn",
            "description": "Start a sub-agent: a separate Faden chat in its own git worktree and branch, \
                working on `task` in parallel. `name` names its worktree folder and branch <name>, and is how humans \
                find it in the sidebar. The worktree is of your repo unless `repo` names another. It merges its own work into the default branch and reports back to you via \
                notify_parent. With peer=true it is instead an independent top-level chat the human steers: no \
                reports to you and no merging on its own; use it for independent work, not for work you \
                need the result of. Returns its chat id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Short kebab-case name for the work, e.g. restart-resume or approval-cards."},
                    "task": {"type": "string", "description": "Complete, self-contained instructions."},
                    "harness": {"type": "string", "enum": ["claude", "codex"], "description": "Defaults to your own harness."},
                    "model": {"type": "string"},
                    "repo": {"type": "string", "description": "Absolute path to a git repo to work in; default: yours."},
                    "peer": {"type": "boolean", "default": false, "description": "Start it as your peer, not your sub-agent."}
                },
                "required": ["name", "task"]
            }
        },
        {
            "name": "notify_parent",
            "description": "Report to the chat that spawned you. wake=true starts a turn in the parent \
                (use when done, blocked, or a decision is needed); wake=false only informs it, and \
                the parent sees the note with its next message. The human sees reports collapsed \
                unless attention=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "wake": {"type": "boolean", "default": false},
                    "attention": {"type": "boolean", "default": false, "description": "True only when a human must decide or act; done/progress reports are false."}
                },
                "required": ["text"]
            }
        },
        {
            "name": "rename",
            "description": "Retitle your own chat in the human's sidebar when the topic has changed. \
                A branch named after the old title is renamed to match, if you are alone in its worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {"name": {"type": "string", "description": "A few words, at most 60 characters."}},
                "required": ["name"]
            }
        },
        {
            "name": "set_status",
            "description": "Set the work status of your own Faden chat. Use in_progress when working, \
                in_review when the work is ready for review, done when it is complete, canceled \
                when the task was called off, or backlog when it is deferred. A human's status override takes precedence.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {"type": "string", "enum": ["backlog", "in_progress", "in_review", "done", "canceled"]}
                },
                "required": ["status"],
                "additionalProperties": false
            }
        },
        {
            "name": "todos",
            "description": "Keep the human's todo list for this chat; call it whenever an item starts, \
                changes or finishes. Each call replaces the whole list. Items are the plan's tasks: \
                don't add small fixes, follow-ups or side quests as items; only the human adds tasks, \
                you update status, agents and notes. A task may gather several agents over time, \
                but keep at most one running. The human edits the list too: a call made before you \
                saw their edit is refused with the current list to merge into.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "items": {"type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string"},
                            "status": {"type": "string", "enum": ["open", "running", "waiting", "done"]},
                            "agents": {"type": "array", "items": {"type": "string"}, "description": "Names or chat ids of the sub-agents on it."},
                            "note": {"type": "string"}
                        },
                        "required": ["title", "status"]
                    }}
                },
                "required": ["items"]
            }
        }
    ])
}

/// `--permission-prompt-tool`: block until the human answers.
// ponytail: one plain JSON reply after up to 10 min, no SSE progress.
async fn approve(d: &Daemon, chat: &str, args: &Value) -> Value {
    let tool = args["tool_name"].as_str().unwrap_or_default().to_string();
    let input = args["input"].clone();
    let answer = request_approval(d, chat, tool, input.clone()).await;
    json!({"content": [{"type": "text", "text": decision(answer, input).to_string()}]})
}

/// The answer shape Claude Code expects from a permission prompt tool.
/// An AskUserQuestion gets the human's picks as `answers` in its input.
fn decision(answer: Option<Value>, mut input: Value) -> Value {
    match answer {
        Some(a) => {
            if a.is_object() {
                input["answers"] = a;
            }
            json!({"behavior": "allow", "updatedInput": input})
        }
        None => {
            json!({"behavior": "deny", "message": "denied in Faden (by the user, or unanswered for 10 minutes)"})
        }
    }
}

fn call(d: &Daemon, chat: &str, name: &Value, args: &Value) -> Value {
    let res = match name.as_str().unwrap_or_default() {
        "spawn" => {
            let harness = match args["harness"].as_str() {
                Some("codex") => Some(Harness::Codex),
                Some("claude") => Some(Harness::Claude),
                _ => None, // the parent's
            };
            let name = args["name"].as_str().unwrap_or_default();
            let task = args["task"].as_str().unwrap_or_default();
            let model = args["model"].as_str().map(String::from);
            let repo = args["repo"].as_str();
            let peer = args["peer"].as_bool().unwrap_or(false);
            spawn_subagent(d, chat, name, task, harness, model, repo, peer)
        }
        "notify_parent" => {
            let text = args["text"].as_str().unwrap_or_default();
            let flag = |k: &str| args[k].as_bool().unwrap_or(false);
            // An agent that misnames the argument would otherwise wake its parent with nothing.
            if text.trim().is_empty() {
                Err("text is empty: put your report in `text`".into())
            } else {
                notify_parent(d, chat, text, flag("wake"), flag("attention"))
            }
        }
        "rename" => set_name(d, chat, args["name"].as_str().unwrap_or_default()),
        "set_status" => serde_json::from_value(args["status"].clone())
            .map_err(|e| format!("invalid status: {e}"))
            .and_then(|status| set_status(d, chat, StatusUpdate::Agent(status)))
            .map(|overridden| {
                if overridden {
                    "session status saved; a human override is active".into()
                } else {
                    "session status updated".into()
                }
            }),
        "todos" => set_todos(d, chat, args["items"].clone()),
        other => Err(format!("unknown tool {other}")),
    };
    let (text, is_error) = match res {
        Ok(t) => (t, false),
        Err(e) => (e, true),
    };
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_decisions() {
        let input = json!({"command": "ls"});
        assert_eq!(
            decision(Some(Value::Null), input.clone()),
            json!({"behavior": "allow", "updatedInput": {"command": "ls"}})
        );
        assert_eq!(decision(None, input)["behavior"], "deny");
        let ask = json!({"questions": []});
        let picks = json!({"Which?": "A"});
        assert_eq!(
            decision(Some(picks.clone()), ask)["updatedInput"]["answers"],
            picks
        );
    }
}
