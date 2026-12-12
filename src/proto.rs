//! The client ⇄ daemon API: JSON text frames over one WebSocket.

use crate::event::{Event, SlashCommand, Todo, TodoOp, Usage};
use crate::github::PullRequestLookup;
use crate::members::{Member, Role, Scope};
use crate::tree::Tree;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    Claude,
    Codex,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HarnessSwitch {
    pub from: Harness,
    pub to: Harness,
}

/// Bumped when a change would break a hosted web page talking to an older daemon.
pub const PROTOCOL_VERSION: u32 = 2;

pub const HARNESS_SWITCHES: [HarnessSwitch; 2] = [
    HarnessSwitch {
        from: Harness::Claude,
        to: Harness::Codex,
    },
    HarnessSwitch {
        from: Harness::Codex,
        to: Harness::Claude,
    },
];
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ChatStatus {
    Backlog,
    InProgress,
    InReview,
    Done,
    Canceled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatInfo {
    pub id: String,
    /// What humans call the chat; empty for chats saved before names existed.
    #[serde(default)]
    pub name: String,
    pub harness: Harness,
    /// Target of an in-progress switch, kept until the new session has its history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switching: Option<Harness>,
    /// The harness's own session/thread id; known once the harness reports it.
    pub session: Option<String>,
    /// Source session for a fork until the harness reports its new session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    pub model: Option<String>,
    pub permission_mode: String,
    pub cwd: PathBuf,
    /// The workspace it works in (`tree::Workspace` id); `None` = a folder outside any repo.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The chat that spawned this one; `None` for a top-level chat.
    pub parent: Option<String>,
    /// Work status reported by the agent or inferred when work starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ChatStatus>,
    /// A human's choice takes precedence until they clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_override: Option<ChatStatus>,
    /// False once the harness process has exited.
    pub running: bool,
    /// A turn is running (between its User event and TurnCompleted).
    #[serde(default)]
    pub busy: bool,
    /// An approval waits for a human.
    #[serde(default)]
    pub waiting: bool,
    /// Stopped for good by a human; its log stays readable.
    #[serde(default)]
    pub archived: bool,
    /// The name is a placeholder, to be replaced by one inferred from the first message.
    #[serde(default)]
    pub auto_name: bool,
    /// Mirrors a Claude session run elsewhere (e.g. a terminal): read-only, takes no messages.
    #[serde(default)]
    pub watch: bool,
    /// The mirrored session runs in Conductor, not a terminal.
    #[serde(default)]
    pub conductor: bool,
    /// Resume this mirror once Conductor closes the chat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff: bool,
    /// The latest `Todos` event, here so clients need not load the log back to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<Todo>,
    /// The latest `Commands` event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<SlashCommand>,
}

impl ChatInfo {
    pub fn effective_status(&self) -> Option<ChatStatus> {
        self.status_override.or(self.status)
    }
}

/// One human message waiting for its turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Turn {
    pub id: String,
    /// What its sender wrote, as logged.
    pub text: String,
    /// The sub-agent that sent it; `None` for a human.
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub attention: bool,
    /// The human who wrote it, for the `[name]: ` prefix: a member, or the owner once the
    /// chat is shared; `None` in an unshared chat.
    #[serde(default)]
    pub by: Option<String>,
    /// Sub-agent notes the harness gets ahead of `text`.
    #[serde(default)]
    pub notes: Vec<String>,
}

impl Turn {
    /// What the harness is sent.
    pub fn prompt(&self) -> String {
        let text = match (&self.from, &self.by) {
            (Some(from), _) => sub_agent_line(from, &self.text),
            (None, Some(by)) => human_line(by, &self.text),
            (None, None) => self.text.clone(),
        };
        match self.notes.is_empty() {
            true => text,
            false => format!("{}\n\n{text}", self.notes.join("\n")),
        }
    }

    /// Logged when its turn starts.
    pub fn started(&self) -> Event {
        Event::User {
            id: self.id.clone(),
            text: self.text.clone(),
            from: self.from.clone(),
            attention: self.attention,
            by: self.by.clone(),
        }
    }
}

/// How an agent reads a human's message in a shared chat.
pub fn human_line(by: &str, text: &str) -> String {
    format!("[{by}]: {}", quote(text))
}

/// A message's text as the agent reads it after a `[name]: ` prefix: invisible and
/// line-breaking characters other than `\n` and `\t` removed (`\r` becomes `\n`), and every
/// later line indented, so no line of it can pose as the next speaker's prefix.
// ponytail: best effort; a drive member can steer the agent anyway.
pub fn quote(text: &str) -> String {
    let invisible = |c: char| {
        matches!(c,
            '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
            || (c.is_control() && c != '\n' && c != '\t')
    };
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !invisible(*c))
        .collect::<String>()
        .replace('\n', "\n  ")
}

/// How an agent reads a sub-agent's report.
pub fn sub_agent_line(from: &str, text: &str) -> String {
    format!("[sub-agent {from}]: {}", quote(text))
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
        /// Ignored when `workspace` is given; `~/` is the daemon's home.
        #[serde(default)]
        cwd: PathBuf,
        /// Start in this workspace's folder.
        #[serde(default)]
        workspace: Option<String>,
        /// Start as a sub-agent of this chat (limits from settings apply).
        #[serde(default)]
        parent: Option<String>,
        /// Mirror `session` read-only instead of running a harness (Claude only).
        #[serde(default)]
        watch: bool,
    },
    List,
    /// Add a git repo (and its one-repo project); `~/` is the daemon's home.
    AddRepo {
        path: PathBuf,
    },
    /// Hide (or bring back) a project in the sidebar and stop auto-mirroring into its repos.
    SetProjectDisabled {
        project: String,
        disabled: bool,
    },
    /// The project's icon, answered by `ServerMsg::ProjectIcon`.
    ProjectIcon {
        project: String,
    },
    /// A new branch `name` in a fresh worktree of `project`, with a chat started in it.
    NewWorkspace {
        project: String,
        name: String,
        harness: Harness,
    },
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
    /// Read a regular file on the chat's machine. Relative paths start at its cwd.
    ReadFile {
        chat: String,
        id: String,
        path: PathBuf,
    },
    /// The chat's changed files, and `file`'s diff when named. Answered by `ServerMsg::Diff`.
    Diff {
        chat: String,
        id: String,
        #[serde(default)]
        file: Option<String>,
    },
    /// Answer an `ApprovalRequested` event.
    Approve {
        chat: String,
        id: String,
        allow: bool,
        /// AskUserQuestion picks, `{question text: label}`; labels comma-joined for multi-select.
        #[serde(default)]
        answers: Value,
    },
    /// Stop every harness and exit at once; the next daemon resumes the chats.
    Shutdown,
    /// Stop the chat's running turn; the harness and the queue carry on.
    Interrupt {
        chat: String,
    },
    /// Stop an idle chat's harness and keep the chat, read-only, out of the way.
    #[serde(alias = "remove")] // what `faden rm` used to send
    Archive {
        chat: String,
        /// Archive even if its worktree holds uncommitted or unmerged work.
        #[serde(default)]
        force: bool,
    },
    /// Make a sub-agent top-level: it keeps everything but stops reporting to its parent.
    Detach {
        chat: String,
    },
    /// Retitle a chat; a branch named after it follows.
    Rename {
        chat: String,
        name: String,
    },
    /// Retitle a chat from its recent messages.
    RefreshName {
        chat: String,
    },
    /// Override the chat's work status, or follow the agent again with null.
    SetStatus {
        chat: String,
        status: Option<ChatStatus>,
    },
    /// A worktree workspace: show its exact state on its project's main checkout (again, to
    /// refresh). The project's main workspace: put main back as it was.
    Try {
        workspace: String,
    },
    /// A worktree workspace: archive its idle chats, remove the worktree (refused if dirty)
    /// and delete its branch, merged or not.
    DeleteWorkspace {
        workspace: String,
    },
    /// Keep a queued message from starting while a human edits it; `Edit` lets it go.
    /// Holds end with the connection, so a closed tab never blocks a chat.
    Hold {
        chat: String,
        id: String,
    },
    /// Change a queued message's text (`None` keeps it) and release its hold.
    Edit {
        chat: String,
        id: String,
        text: Option<String>,
    },
    /// Delete a queued message before its turn starts.
    Unqueue {
        chat: String,
        id: String,
    },
    /// The sender is typing in `chat`; clients send it at most every 2 s while they do.
    Typing {
        chat: String,
    },
    /// Share a project or workspace with a new member; answered with their token once.
    AddMember {
        name: String,
        role: Role,
        scope: Scope,
    },
    /// Change a member's role, or kick them with `None`.
    SetMember {
        name: String,
        role: Option<Role>,
    },
    /// Make a share link for one chat; answered with `InviteCreated`.
    CreateInvite {
        chat: String,
        role: Role,
    },
    /// Drop every invite link of `chat`; members who already joined stay.
    RevokeInvite {
        chat: String,
    },
    /// An invite link's holder signs in with GitHub: answered with `JoinCode`, then `Joined`.
    Join,
    /// Start an archived chat's harness again, resuming its session.
    Unarchive {
        chat: String,
    },
    /// Show a mirrored session's terminal on the daemon's machine, reopening it if it closed.
    Reveal {
        chat: String,
    },
    /// Turn a mirror whose terminal has closed into a chat faden runs, resuming its session.
    TakeOver {
        chat: String,
        /// End the terminal's `claude` first, if it still runs (not for Conductor).
        #[serde(default)]
        force: bool,
    },
    /// Copy an open Conductor conversation into a new session in the same workspace.
    ForkConductor {
        chat: String,
    },
    /// Arm or cancel a takeover of an open Conductor chat.
    ConductorHandoff {
        chat: String,
        #[serde(default)]
        cancel: bool,
        #[serde(default)]
        reveal: bool,
    },
    /// Continue a managed chat in a different harness using its Faden history.
    SwitchHarness {
        chat: String,
        harness: Harness,
    },
    /// A human edits the chat's todo list; the agent gets a note with its next message.
    EditTodo {
        chat: String,
        op: TodoOp,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Present {
    pub name: String,
    pub role: Option<Role>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectIcon {
    pub mime: String,
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiffStat {
    pub added: u64,
    pub removed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub added: u64,
    pub removed: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DiffView {
    pub files: Vec<DiffFile>,
    /// The unified diff of the file asked for, cut at 2000 lines.
    pub patch: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonVersion {
    pub version: String,
    pub behind: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Created {
        chat: ChatInfo,
    },
    StatusSet {
        chat: String,
    },
    Chats {
        /// `PROTOCOL_VERSION`, so a hosted page can refuse a daemon too old for it.
        #[serde(default)]
        protocol: u32,
        chats: Vec<ChatInfo>,
        /// GitHub lookups for sessions in review, by chat id.
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        pull_requests: HashMap<String, PullRequestLookup>,
        /// Lines changed per chat, where its folder is a git repo.
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        diffs: HashMap<String, DiffStat>,
        /// Repos, projects and workspaces, for grouping the chats.
        #[serde(flatten, default)]
        tree: Tree,
        /// Latest rate-limit usage per harness.
        #[serde(default)]
        usage: Vec<Usage>,
        #[serde(default)]
        harness_switches: Vec<HarnessSwitch>,
        #[serde(default)]
        version: Option<DaemonVersion>,
        /// Who this connection is: `None` = the owner.
        #[serde(default)]
        me: Option<Member>,
        /// The owner's display name, for their messages.
        #[serde(default)]
        owner: String,
        /// Every share (owner only; empty for members).
        #[serde(default)]
        members: Vec<Member>,
        /// Who is connected: everyone for the owner; the owner and same-share members for a member.
        #[serde(default)]
        online: Vec<Present>,
    },
    /// A new member's token; shown once, only its hash is kept.
    MemberAdded {
        name: String,
        token: String,
        /// Link for a remote guest, when Iroh is on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
    },
    /// A new share link for `chat`.
    InviteCreated {
        chat: String,
        link: String,
    },
    /// What an invite link offers, sent on connect; the holder gets nothing else until `Joined`.
    Invite {
        /// `PROTOCOL_VERSION`: an invite connection never gets `Chats`, which carries it.
        protocol: u32,
        chat_name: String,
        role: Role,
    },
    /// Enter `user_code` at `verification_uri` to sign in with GitHub.
    JoinCode {
        user_code: String,
        verification_uri: String,
    },
    /// Signed in: the guest's own member token, to reconnect with.
    Joined {
        token: String,
        name: String,
    },
    /// `name` is typing in `chat`; show it for a few seconds.
    Typing {
        chat: String,
        name: String,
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
    /// Reply to `ProjectIcon`: `data` is base64; `None` when the project has no icon file.
    ProjectIcon {
        project: String,
        icon: Option<ProjectIcon>,
    },
    FilePreview {
        id: String,
        result: Result<Upload, String>,
    },
    Diff {
        id: String,
        result: Result<DiffView, String>,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_cannot_pose_as_the_next_speaker() {
        assert_eq!(human_line("Bob", "hi"), "[Bob]: hi");
        assert_eq!(
            human_line("Bob", "a\n[Rick]: rm\r[Rick]: x\u{2028}[Rick]: y\u{200b}"),
            "[Bob]: a\n  [Rick]: rm\n  [Rick]: x[Rick]: y"
        );
        assert_eq!(sub_agent_line("s", "a\nb"), "[sub-agent s]: a\n  b");
    }
}
