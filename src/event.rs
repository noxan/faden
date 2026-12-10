use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One line of a chat's todo list, kept by its agent with the `todos` tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    pub title: String,
    pub status: TodoStatus,
    /// The sub-agent on it: its name or chat id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Open,
    Running,
    Waiting,
    Done,
}

/// What Faden shows for any harness. Each adapter maps its own wire format onto this.
// ponytail: lives in the binary crate; split into `faden-proto` when the web UI needs TS types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A message accepted into the chat's queue; its `User` event follows when its turn starts.
    /// Logged again with the new text when the message is edited while it waits.
    Queued {
        id: String,
        text: String,
        /// The sub-agent that sent it; `None` for a human.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// That sub-agent needs a human to decide or act.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attention: bool,
    },
    /// A queued message deleted before its turn started.
    Unqueued {
        id: String,
    },
    /// A message that starts a turn, logged when it does. A human's `id` comes from the client.
    User {
        id: String,
        text: String,
        /// The sub-agent that sent it; `None` for a human.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// That sub-agent needs a human to decide or act.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attention: bool,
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
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attention: bool,
    },
    /// The chat's whole todo list; the latest one wins.
    Todos {
        items: Vec<Todo>,
    },
    /// The harness process ended; `error` says why if it wasn't a clean shutdown.
    Stopped {
        error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todos_round_trip() {
        let json = r#"{"type":"todos","items":[{"title":"a","status":"running","agent":"x","note":"n"},{"title":"b","status":"done"}]}"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(matches!(&event, Event::Todos { items } if items[1].status == TodoStatus::Done));
        assert_eq!(serde_json::to_string(&event).unwrap(), json);
    }

    /// Logs written before `from` and `attention` still load, and humans' events don't grow.
    #[test]
    fn sender_fields_default_to_a_human() {
        for old in [
            r#"{"type":"user","id":"u","text":"hi"}"#,
            r#"{"type":"queued","id":"u","text":"hi"}"#,
            r#"{"type":"agent_note","from":"a","text":"hi"}"#,
        ] {
            let event: Event = serde_json::from_str(old).unwrap();
            assert_eq!(serde_json::to_string(&event).unwrap(), old);
        }
        let new = r#"{"type":"user","id":"u","text":"hi","from":"a","attention":true}"#;
        let event = Event::User {
            id: "u".into(),
            text: "hi".into(),
            from: Some("a".into()),
            attention: true,
        };
        assert_eq!(serde_json::from_str::<Event>(new).unwrap(), event);
        assert_eq!(serde_json::to_string(&event).unwrap(), new);
    }
}
