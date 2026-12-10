use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What Faden shows for any harness. Each adapter maps its own wire format onto this.
// ponytail: lives in the binary crate; split into `faden-proto` when the web UI needs TS types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A human message accepted into the chat's queue; its `User` event follows when its turn starts.
    Queued {
        id: String,
        text: String,
    },
    /// A human message, logged when its turn starts. `id` comes from the client.
    User {
        id: String,
        text: String,
    },
    SessionStarted {
        session_id: String,
    },
    // ponytail: whole text blocks only; add TextDelta when the UI streams tokens.
    Text {
        text: String,
    },
    ToolStarted {
        id: String,
        name: String,
        input: Value,
    },
    ToolFinished {
        id: String,
        output: String,
        is_error: bool,
    },
    TurnCompleted {
        usage: Option<Value>,
    },
    Error {
        message: String,
    },
    /// The harness wants a human's go-ahead; answered with `ClientMsg::Approve`.
    ApprovalRequested {
        id: String,
        tool: String,
        input: Value,
    },
    ApprovalResolved {
        id: String,
        allow: bool,
    },
    /// This chat spawned a sub-agent; `chat` is its id.
    SubagentStarted {
        chat: String,
        name: String,
        task: String,
    },
    /// A note from a sub-agent (via `notify_parent`), shown in the parent chat.
    AgentNote {
        from: String,
        text: String,
    },
    /// The harness process ended; `error` says why if it wasn't a clean shutdown.
    Stopped {
        error: Option<String>,
    },
}
