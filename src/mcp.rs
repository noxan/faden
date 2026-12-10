//! Faden's tools for agents, as a minimal MCP server (JSON-RPC over HTTP POST, JSON replies).
//! Every chat's harness is started with `http://127.0.0.1:<port>/mcp/<chat>?token=…`.

use crate::daemon::{Daemon, notify_parent, spawn_subagent};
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
    // ponytail: one daemon-wide token, so an agent could act as another chat; per-chat tokens
    // when untrusted agents share a daemon (an agent can read ~/.faden/token anyway).
    if auth.token != *d.token {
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
            "name": "spawn",
            "description": "Start a sub-agent: a separate Faden chat in its own git worktree and branch, \
                working on `task` in parallel. `name` names its worktree folder and branch faden/<name>, and is how humans \
                find it in the sidebar. It merges its own work into the default branch and reports back to you via \
                notify_parent. Returns its chat id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Short kebab-case name for the work, e.g. restart-resume or approval-cards."},
                    "task": {"type": "string", "description": "Complete, self-contained instructions."},
                    "harness": {"type": "string", "enum": ["claude", "codex"], "default": "claude"},
                    "model": {"type": "string"}
                },
                "required": ["name", "task"]
            }
        },
        {
            "name": "notify_parent",
            "description": "Report to the chat that spawned you. wake=true starts a turn in the parent \
                (use when done, blocked, or a decision is needed); wake=false only informs it, and \
                the parent sees the note with its next message.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "wake": {"type": "boolean", "default": false}
                },
                "required": ["text"]
            }
        }
    ])
}

fn call(d: &Daemon, chat: &str, name: &Value, args: &Value) -> Value {
    let res = match name.as_str().unwrap_or_default() {
        "spawn" => {
            let harness = match args["harness"].as_str() {
                Some("codex") => Harness::Codex,
                _ => Harness::Claude,
            };
            let name = args["name"].as_str().unwrap_or_default();
            let task = args["task"].as_str().unwrap_or_default();
            let model = args["model"].as_str().map(String::from);
            spawn_subagent(d, chat, name, task, harness, model)
        }
        "notify_parent" => {
            let text = args["text"].as_str().unwrap_or_default();
            notify_parent(d, chat, text, args["wake"].as_bool().unwrap_or(false))
        }
        other => Err(format!("unknown tool {other}")),
    };
    let (text, is_error) = match res {
        Ok(t) => (t, false),
        Err(e) => (e, true),
    };
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}
