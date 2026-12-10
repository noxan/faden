use serde::Serialize;
use serde_json::Value;

/// What Faden shows for any harness. Each adapter maps its own wire format onto this.
// ponytail: lives in the binary crate; split into `faden-proto` when the web UI needs TS types.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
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
}
