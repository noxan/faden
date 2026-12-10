//! The client ⇄ daemon API: JSON text frames over one WebSocket.

use crate::event::Event;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    Claude,
    Codex,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatInfo {
    pub id: String,
    /// What humans call the chat; empty for chats saved before names existed.
    #[serde(default)]
    pub name: String,
    pub harness: Harness,
    /// The harness's own session/thread id; known once the harness reports it.
    pub session: Option<String>,
    pub model: Option<String>,
    pub permission_mode: String,
    pub cwd: PathBuf,
    /// The chat that spawned this one; `None` for a top-level chat.
    pub parent: Option<String>,
    /// False once the harness process has exited.
    pub running: bool,
    /// A turn is running (between its User event and TurnCompleted).
    #[serde(default)]
    pub busy: bool,
    /// Stopped for good by a human; its log stays readable.
    #[serde(default)]
    pub archived: bool,
    /// The name is a placeholder, to be replaced by one inferred from the first message.
    #[serde(default)]
    pub auto_name: bool,
}

/// One human message waiting for its turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Start a harness process; resume `session` if given.
    Create {
        harness: Harness,
        /// Empty = the daemon picks one.
        #[serde(default)]
        name: String,
        session: Option<String>,
        model: Option<String>,
        permission_mode: String,
        cwd: PathBuf,
        /// Start as a sub-agent of this chat (limits from settings apply).
        #[serde(default)]
        parent: Option<String>,
    },
    List,
    /// Stream a chat's events with `seq > after_seq`, then live. `None` = live only.
    /// `tail` instead starts with the last `tail` events.
    Subscribe {
        chat: String,
        after_seq: Option<u64>,
        #[serde(default)]
        tail: Option<u64>,
    },
    /// Up to `limit` events before `before_seq`, for loading older history on demand.
    History {
        chat: String,
        before_seq: u64,
        limit: u64,
    },
    /// Answer an `ApprovalRequested` event.
    Approve {
        chat: String,
        id: String,
        allow: bool,
    },
    /// Stop an idle chat and forget it: its log, queue, and a clean sub-agent worktree.
    Remove {
        chat: String,
    },
    /// Stop every harness and exit at once; the next daemon resumes the chats.
    Shutdown,
    /// Stop an idle chat's harness and keep the chat, read-only, out of the way.
    Archive {
        chat: String,
    },
    /// Queue a message; turns run one at a time in order.
    Send {
        chat: String,
        id: String,
        text: String,
        /// Saved on the daemon's machine; their paths are appended to `text`.
        #[serde(default)]
        files: Vec<Upload>,
    },
}

/// A file sent with a message.
#[derive(Debug, Serialize, Deserialize)]
pub struct Upload {
    pub name: String,
    /// Base64 of the file's bytes.
    pub data: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Created {
        chat: ChatInfo,
    },
    Chats {
        chats: Vec<ChatInfo>,
    },
    Event {
        chat: String,
        seq: u64,
        event: Event,
    },
    /// Reply to `History`: `events[0]` has seq `first_seq`.
    History {
        chat: String,
        first_seq: u64,
        events: Vec<Event>,
    },
    Error {
        message: String,
    },
}
