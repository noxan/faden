use crate::proto::Harness;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One line of a chat's todo list, kept by its agent with the `todos` tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    pub title: String,
    pub status: TodoStatus,
    /// The sub-agents on it: names or chat ids. Also reads the old single `agent` string.
    #[serde(
        default,
        alias = "agent",
        deserialize_with = "one_or_many",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A string or a list of strings, as a list.
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Open,
    Running,
    Waiting,
    Done,
}

/// One human edit to a todo list, sent from the board. Items are named by title, not index,
/// so an edit still lands on the right item after the agent rewrote the list meanwhile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TodoOp {
    Add {
        title: String,
    },
    Rename {
        title: String,
        to: String,
    },
    Status {
        title: String,
        to: TodoStatus,
    },
    Delete {
        title: String,
    },
    /// Set who is on it; empty unassigns.
    Assign {
        title: String,
        agents: Vec<String>,
    },
}

impl TodoOp {
    /// Apply to `items`; returns what changed, as the agent is told.
    // ponytail: duplicate titles edit the first match; key items by id if agents repeat titles.
    pub fn apply(&self, items: &mut Vec<Todo>) -> Result<String, String> {
        let find = |items: &[Todo], t: &str| {
            items
                .iter()
                .position(|i| i.title == t)
                .ok_or(format!("no todo {t:?}"))
        };
        Ok(match self {
            TodoOp::Add { title } => {
                items.push(Todo {
                    title: title.clone(),
                    status: TodoStatus::Open,
                    agents: vec![],
                    note: None,
                });
                format!("added {title:?}")
            }
            TodoOp::Rename { title, to } => {
                let i = find(items, title)?;
                items[i].title = to.clone();
                format!("renamed {title:?} to {to:?}")
            }
            TodoOp::Status { title, to } => {
                let i = find(items, title)?;
                items[i].status = *to;
                let to = serde_json::to_value(to).unwrap();
                format!("marked {title:?} {}", to.as_str().unwrap())
            }
            TodoOp::Assign { title, agents } => {
                let i = find(items, title)?;
                items[i].agents = agents.clone();
                match agents.is_empty() {
                    true => format!("unassigned {title:?}"),
                    false => format!("assigned {title:?} to {}", agents.join(", ")),
                }
            }
            TodoOp::Delete { title } => {
                let i = find(items, title)?;
                items.remove(i);
                format!("removed {title:?}")
            }
        })
    }
}

/// One rate-limit window of an account.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// Used share, 0-100.
    pub pct: f64,
    /// Unix seconds.
    pub resets_at: Option<u64>,
}

/// An account's rate-limit usage. Per account, not per chat: the daemon keeps the latest
/// per harness and never logs it. A `None` window is unchanged, not zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub harness: Harness,
    pub five_hour: Option<Window>,
    pub weekly: Option<Window>,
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
        /// The human who wrote it, if not the owner (members only).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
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
        /// The human who wrote it, if not the owner (members only).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    SessionStarted {
        session_id: String,
    },
    HarnessChanged {
        from: Harness,
        to: Harness,
    },
    /// The slash commands the harness runs itself.
    Commands {
        commands: Vec<SlashCommand>,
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
        /// Who wrote it: `None` for the agent, `Some("human")` for a board edit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// Account usage, from any chat of the harness; kept by the daemon, not in the chat's log.
    Usage(Usage),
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
        let json = r#"{"type":"todos","items":[{"title":"a","status":"running","agents":["x"],"note":"n"},{"title":"b","status":"done"}]}"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(
            matches!(&event, Event::Todos { items, .. } if items[1].status == TodoStatus::Done)
        );
        assert_eq!(serde_json::to_string(&event).unwrap(), json);
    }

    /// Old logs and calls name one `agent`; both forms load as a list, saved as `agents`.
    #[test]
    fn todo_agents_one_or_many() {
        let old: Todo =
            serde_json::from_str(r#"{"title":"a","status":"open","agent":"x"}"#).unwrap();
        assert_eq!(old.agents, ["x"]);
        let json = r#"{"title":"WP5 transport","status":"running","agents":["transport-choice","iroh-browser-spike"]}"#;
        let new: Todo = serde_json::from_str(json).unwrap();
        assert_eq!(new.agents, ["transport-choice", "iroh-browser-spike"]);
        assert_eq!(serde_json::to_string(&new).unwrap(), json);
        let none: Todo = serde_json::from_str(r#"{"title":"a","status":"open"}"#).unwrap();
        assert!(none.agents.is_empty());
        assert_eq!(
            serde_json::to_string(&none).unwrap(),
            r#"{"title":"a","status":"open"}"#
        );
    }

    #[test]
    fn todo_ops_say_what_changed() {
        let mut items = vec![];
        let ops: Vec<TodoOp> = serde_json::from_str(
            r#"[{"kind":"add","title":"a"},{"kind":"add","title":"b"},
                {"kind":"rename","title":"a","to":"c"},{"kind":"status","title":"c","to":"done"},
                {"kind":"delete","title":"b"},
                {"kind":"assign","title":"c","agents":["x","y"]}]"#,
        )
        .unwrap();
        let said: Vec<String> = ops.iter().map(|o| o.apply(&mut items).unwrap()).collect();
        assert_eq!(
            said.join("; "),
            r#"added "a"; added "b"; renamed "a" to "c"; marked "c" done; removed "b"; assigned "c" to x, y"#
        );
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].title.as_str(), items[0].status),
            ("c", TodoStatus::Done)
        );
        let gone = TodoOp::Delete { title: "b".into() };
        assert_eq!(gone.apply(&mut items), Err(r#"no todo "b""#.into()));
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
            by: None,
        };
        assert_eq!(serde_json::from_str::<Event>(new).unwrap(), event);
        assert_eq!(serde_json::to_string(&event).unwrap(), new);
    }
}

/// A slash command the harness offers, for the UI's autocomplete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlashCommand {
    /// Without the slash.
    pub name: String,
    pub description: String,
    /// E.g. `<model>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Known values of its argument.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<Arg>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Arg {
    pub value: String,
    pub description: String,
}
