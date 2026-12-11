//! Portable conversation history for a new harness.

use crate::event::Event;
use crate::proto::{human_line, sub_agent_line};
use serde::Serialize;

#[derive(Serialize)]
#[serde(tag = "role", content = "text", rename_all = "snake_case")]
pub enum Message {
    User(String),
    Assistant(String),
}

pub fn transcript(log: &[Event]) -> Vec<Message> {
    log.iter()
        .filter_map(|event| match event {
            Event::User { text, from, by, .. } => Some(Message::User(match (from, by) {
                (Some(from), _) => sub_agent_line(from, text),
                (None, Some(by)) => human_line(by, text),
                (None, None) => text.clone(),
            })),
            Event::Text { text } => Some(Message::Assistant(text.clone())),
            Event::ToolStarted { id, name, input } => Some(Message::Assistant(format!(
                "Historical tool call {id} ({name}): {input}"
            ))),
            Event::ToolFinished {
                id,
                output,
                is_error,
            } => {
                let result = if *is_error { "error" } else { "output" };
                Some(Message::Assistant(format!(
                    "Historical tool {result} for {id}:\n{output}"
                )))
            }
            Event::AgentNote { from, text, .. } => {
                Some(Message::Assistant(sub_agent_line(from, text)))
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Turn;

    #[test]
    fn transcript_transfers_completed_history_without_queued_messages() {
        let log = [
            Turn {
                text: "Continue the implementation".into(),
                ..Default::default()
            }
            .started(),
            Event::ToolStarted {
                id: "read1".into(),
                name: "Read".into(),
                input: serde_json::json!({"path": "notes.md"}),
            },
            Event::ToolFinished {
                id: "read1".into(),
                output: "Build succeeded".into(),
                is_error: false,
            },
            Event::Queued {
                id: "next".into(),
                text: "Run again".into(),
                from: None,
                attention: false,
                by: None,
            },
        ];
        let history = transcript(&log);
        assert!(matches!(&history[..], [
            Message::User(user),
            Message::Assistant(call),
            Message::Assistant(result),
        ] if user == "Continue the implementation"
            && call.contains("notes.md")
            && result.contains("Build succeeded")));
    }
}
