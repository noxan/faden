//! `faden serve`: owns harness processes and their event logs. Clients talk to it over a
//! WebSocket on 127.0.0.1; a browser closing or a CLI exiting never touches a running agent.

use crate::event::Event;
use crate::proto::{ChatInfo, ClientMsg, Harness, ServerMsg, Turn};
use crate::{claude, codex};
use anyhow::Context;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

pub const PORT: u16 = 7777;
/// An unanswered approval counts as denied after this.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(600);

struct Chat {
    info: ChatInfo,
    /// Every event, in order; an event's `seq` is its index + 1.
    // ponytail: in memory; after a restart a chat reloads it from the harness's transcript.
    // Persist the log itself if that isn't enough.
    log: Vec<Event>,
    /// Live fan-out to subscribers, as `(seq, event)`.
    live: broadcast::Sender<(u64, Event)>,
    /// Messages waiting for their turn; the runner takes them one at a time.
    inbox: mpsc::Sender<Turn>,
    /// Non-waking sub-agent notes, prepended to this chat's next message.
    notes: Vec<String>,
    /// Approvals waiting for a human, by approval id.
    approvals: HashMap<String, oneshot::Sender<bool>>,
}

#[derive(Clone)]
pub struct Daemon {
    chats: Arc<Mutex<HashMap<String, Chat>>>,
    pub token: Arc<String>,
    settings: Arc<Settings>,
    port: u16,
    /// Set by `Shutdown`: refuse new turns, exit when idle.
    draining: Arc<std::sync::atomic::AtomicBool>,
    /// Pinged when the chat list changes; every connection then pushes the new list.
    changed: broadcast::Sender<()>,
}

/// `~/.faden/settings.json`; every field optional.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Running sub-agents one chat may have at once.
    pub max_subagents: usize,
    /// Deepest level below a top-level chat (1 = children only, 2 = grandchildren too).
    pub max_depth: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_subagents: 10,
            max_depth: 2,
        }
    }
}

fn load_settings() -> anyhow::Result<Settings> {
    let path = std::env::home_dir()
        .context("no home dir")?
        .join(".faden/settings.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("bad {}", path.display())),
        Err(_) => Ok(Settings::default()),
    }
}

pub async fn serve(port: u16, replace: bool) -> anyhow::Result<()> {
    let daemon = Daemon {
        chats: Default::default(),
        token: Arc::new(load_or_create_token()?),
        settings: Arc::new(load_settings()?),
        port,
        draining: Default::default(),
        changed: broadcast::channel(16).0,
    };
    let app = Router::new()
        .route("/", get(upgrade))
        .route("/mcp/{chat}", post(crate::mcp::handle))
        .with_state(daemon.clone());
    let listener = bind(port, replace).await?;
    restore(&daemon)?; // after binding: a second daemon must not start the same agents
    eprintln!("faden: listening on ws://127.0.0.1:{port}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Bind the port; with `replace`, ask the daemon holding it to exit and wait until it has.
async fn bind(port: u16, replace: bool) -> anyhow::Result<tokio::net::TcpListener> {
    let mut asked = false;
    loop {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => return Ok(l),
            Err(e) if replace && e.kind() == std::io::ErrorKind::AddrInUse => {
                if !asked {
                    crate::client::shutdown(port).await?;
                    eprintln!("faden: waiting for the running daemon to finish its turns…");
                    asked = true;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("cannot listen on 127.0.0.1:{port} (running daemon? use --replace)")
                });
            }
        }
    }
}

/// Exit once every chat is idle with an empty queue. Harnesses exit when our pipes close.
async fn drain(d: Daemon) {
    d.draining.store(true, std::sync::atomic::Ordering::SeqCst);
    loop {
        let idle = d.chats.lock().unwrap().values().all(|c| {
            !c.info.busy && c.approvals.is_empty() && c.inbox.capacity() == c.inbox.max_capacity()
        });
        if idle {
            eprintln!("faden: idle, exiting for the new daemon");
            std::process::exit(0);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[derive(Deserialize)]
struct Auth {
    token: String,
}

/// Gate: the per-install token, and no cross-site browser pages (a website can reach localhost).
async fn upgrade(
    State(d): State<Daemon>,
    Query(auth): Query<Auth>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if auth.token != *d.token {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if let Some(origin) = headers.get("origin")
        && !is_local_origin(origin.to_str().unwrap_or_default())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(ws.on_upgrade(move |socket| connection(socket, d)))
}

fn is_local_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let host = rest
        .unwrap_or_default()
        .split([':', '/'])
        .next()
        .unwrap_or_default();
    matches!(host, "localhost" | "127.0.0.1")
}

/// One client connection: requests in, replies and subscribed events out.
async fn connection(mut socket: WebSocket, d: Daemon) {
    // ponytail: unbounded; a stalled client buffers in memory. Bound it if that shows up.
    let (out, mut out_rx) = mpsc::unbounded_channel::<ServerMsg>();
    let mut changed = d.changed.subscribe();
    loop {
        tokio::select! {
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(text))) => {
                    let reply = match serde_json::from_str::<ClientMsg>(&text) {
                        Ok(msg) => handle(&d, msg, &out),
                        Err(e) => Some(error(format!("bad message: {e}"))),
                    };
                    if let Some(reply) = reply {
                        let _ = out.send(reply);
                    }
                }
                Some(Ok(_)) => {} // ping, pong, binary
                _ => return,      // closed or broken
            },
            res = changed.recv() => {
                // Lagged still means "something changed"; Closed can't happen while we run.
                if !matches!(res, Err(broadcast::error::RecvError::Closed)) {
                    let _ = out.send(list(&d));
                }
            }
            Some(msg) = out_rx.recv() => {
                let text = serde_json::to_string(&msg).expect("serialize");
                if socket.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
        }
    }
}

fn handle(d: &Daemon, msg: ClientMsg, out: &mpsc::UnboundedSender<ServerMsg>) -> Option<ServerMsg> {
    match msg {
        ClientMsg::Create {
            harness,
            name,
            session,
            model,
            permission_mode,
            cwd,
            parent,
        } => Some(
            match create(
                d,
                harness,
                name,
                session,
                model,
                permission_mode,
                cwd,
                parent,
            ) {
                Ok(chat) => ServerMsg::Created { chat },
                Err(message) => error(message),
            },
        ),
        ClientMsg::List => Some(list(d)),
        ClientMsg::Subscribe {
            chat,
            after_seq,
            tail,
        } => {
            // Backlog and live receiver are taken under one lock, so no event falls between them.
            let chats = d.chats.lock().unwrap();
            let Some(c) = chats.get(&chat) else {
                return Some(error(format!("no chat {chat}")));
            };
            let len = c.log.len() as u64;
            let after = match tail {
                Some(n) => len.saturating_sub(n),
                None => after_seq.unwrap_or(len),
            };
            let backlog: Vec<Event> = c.log.iter().skip(after as usize).cloned().collect();
            let live = c.live.subscribe();
            drop(chats);
            tokio::spawn(forward(d.clone(), chat, after, backlog, live, out.clone()));
            None
        }
        ClientMsg::History {
            chat,
            before_seq,
            limit,
        } => {
            let chats = d.chats.lock().unwrap();
            let Some(c) = chats.get(&chat) else {
                return Some(error(format!("no chat {chat}")));
            };
            // seq n is log[n - 1]; return seqs [first, before_seq).
            let end = (before_seq.saturating_sub(1) as usize).min(c.log.len());
            let start = end.saturating_sub(limit as usize);
            Some(ServerMsg::History {
                chat: chat.clone(),
                first_seq: start as u64 + 1,
                events: c.log[start..end].to_vec(),
            })
        }
        ClientMsg::Approve { chat, id, allow } => approve(d, &chat, &id, allow).err().map(error),
        ClientMsg::Shutdown => {
            tokio::spawn(drain(d.clone()));
            None
        }
        ClientMsg::Send { chat, id, text } => enqueue(d, &chat, id, text).err().map(error),
    }
}

/// Stream one chat to one client: the backlog after `last`, then live events.
async fn forward(
    d: Daemon,
    chat: String,
    mut last: u64,
    backlog: Vec<Event>,
    mut live: broadcast::Receiver<(u64, Event)>,
    out: mpsc::UnboundedSender<ServerMsg>,
) {
    let send = |seq, event| {
        out.send(ServerMsg::Event {
            chat: chat.clone(),
            seq,
            event,
        })
        .is_ok()
    };
    for event in backlog {
        last += 1;
        if !send(last, event) {
            return;
        }
    }
    loop {
        match live.recv().await {
            Ok((seq, event)) if seq > last => {
                last = seq;
                if !send(seq, event) {
                    return; // client gone
                }
            }
            Ok(_) => {} // already sent with the backlog
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // Fell behind the live buffer: catch up from the log instead.
                let missed: Vec<Event> =
                    d.chats.lock().unwrap()[&chat].log[last as usize..].to_vec();
                for event in missed {
                    last += 1;
                    if !send(last, event) {
                        return;
                    }
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create(
    d: &Daemon,
    harness: Harness,
    name: String,
    session: Option<String>,
    model: Option<String>,
    permission_mode: String,
    cwd: PathBuf,
    parent: Option<String>,
) -> Result<ChatInfo, String> {
    // Clients may be browsers that can't resolve paths: insist on an existing absolute folder.
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(format!(
            "no such folder {} (use an absolute path)",
            cwd.display()
        ));
    }
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("give the chat a name".into());
    }
    let info = ChatInfo {
        id: random_hex(4),
        name,
        harness,
        session,
        model,
        permission_mode,
        cwd,
        parent,
        running: true,
        busy: false,
    };
    start(d, info, true)
}

/// Start a chat's harness. `check` applies the sub-agent limits (skipped when restoring).
fn start(d: &Daemon, info: ChatInfo, check: bool) -> Result<ChatInfo, String> {
    let ChatInfo {
        id,
        harness,
        session,
        model,
        permission_mode,
        cwd,
        parent,
        ..
    } = info.clone();
    // A resumed chat starts with the session's past turns.
    let log = match &session {
        Some(s) => match harness {
            Harness::Claude => claude::history(s),
            Harness::Codex => codex::history(s),
        }
        .unwrap_or_else(|e| {
            vec![Event::Error {
                message: format!("history not loaded: {e:#}"),
            }]
        }),
        None => vec![],
    };
    let (inbox, inbox_rx) = mpsc::channel(32);
    let (live, _) = broadcast::channel(256);
    let chat = Chat {
        info: info.clone(),
        log,
        live,
        inbox,
        notes: vec![],
        approvals: HashMap::new(),
    };
    {
        // Check and insert under one lock, so two spawns at once can't both pass the limit.
        let mut chats = d.chats.lock().unwrap();
        if let (Some(p), true) = (&parent, check) {
            let infos: HashMap<&str, &ChatInfo> =
                chats.iter().map(|(k, c)| (k.as_str(), &c.info)).collect();
            check_spawn(&infos, p, &d.settings)?;
        }
        chats.insert(id.clone(), chat);
        save(d.port, &chats);
        let _ = d.changed.send(());
    }

    let mcp = format!("http://127.0.0.1:{}/mcp/{id}?token={}", d.port, d.token);
    let d = d.clone();
    tokio::spawn(async move {
        // Owns its handles: a borrowing async closure would make this task non-`Send`.
        let ask = {
            let (d, id) = (d.clone(), id.clone());
            move |tool, input| {
                let (d, id) = (d.clone(), id.clone());
                async move { request_approval(&d, &id, tool, input).await }
            }
        };
        let emit = |ev| record(&d, &id, ev);
        let res = match harness {
            Harness::Claude => {
                claude::run(session, model, permission_mode, cwd, mcp, inbox_rx, emit).await
            }
            Harness::Codex => codex::run(session, model, cwd, mcp, inbox_rx, emit, ask).await,
        };
        // ponytail: a dead harness stays dead; restart with resume comes with persistence.
        let error = res.err().map(|e| format!("{e:#}"));
        if parent.is_some() {
            let why = error.as_deref().unwrap_or("exited");
            let _ = notify_parent(&d, &id, &format!("sub-agent stopped: {why}"), false);
        }
        record(&d, &id, Event::Stopped { error });
    });
    Ok(info)
}

/// Queue a turn, prefixed with any pending sub-agent notes.
fn enqueue(d: &Daemon, chat: &str, id: String, text: String) -> Result<(), String> {
    if d.draining.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("the daemon is restarting; send again in a few seconds".into());
    }
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    let queued = Event::Queued {
        id: id.clone(),
        text: text.clone(),
    };
    let text = match c.notes.is_empty() {
        true => text,
        false => format!("{}\n\n{text}", c.notes.join("\n")),
    };
    match c.inbox.try_send(Turn { id, text }) {
        Ok(()) => {
            c.notes.clear();
            // Under the chat lock, so it is logged before the runner can log the turn's User event.
            push(c, queued);
            Ok(())
        }
        Err(mpsc::error::TrySendError::Full(_)) => Err("queue full (32 messages)".into()),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(format!("chat {chat} is not running")),
    }
}

/// The `spawn` tool: a sub-agent of `parent` in a fresh worktree of the parent's repo.
pub fn spawn_subagent(
    d: &Daemon,
    parent: &str,
    name: &str,
    task: &str,
    harness: Harness,
    model: Option<String>,
) -> Result<String, String> {
    if task.trim().is_empty() {
        return Err("task is empty".into());
    }
    check_name(name)?;
    let (cwd, mode) = {
        let chats = d.chats.lock().unwrap();
        let p = &chats.get(parent).ok_or(format!("no chat {parent}"))?.info;
        (p.cwd.clone(), p.permission_mode.clone())
    };
    let branch = format!("faden/{name}");
    let path = worktree(&cwd, name, &branch)?;
    let chat = create(
        d,
        harness,
        name.into(),
        None,
        model,
        mode,
        path.clone(),
        Some(parent.into()),
    )?;
    let brief = format!(
        "You are a sub-agent started by Faden chat {parent}. You work in your own git worktree \
         ({}) on branch {branch}. When your work is ready, commit atomically, rebase on the \
         default branch, fast-forward it to your work and push (no PR); you own that merge. \
         Report to your parent with the `notify_parent` tool \
         (faden MCP server): wake=true when done, blocked or needing a decision; wake=false for \
         progress.\n\nTask:\n{task}",
        path.display()
    );
    enqueue(d, &chat.id, random_hex(8), brief)?;
    Ok(format!(
        "Started sub-agent {} in {} on branch {branch}. It reports back via notify_parent.",
        chat.id,
        path.display()
    ))
}

/// Sub-agent names become folder and branch names: short kebab-case only.
fn check_name(name: &str) -> Result<(), String> {
    let ok = (1..=40).contains(&name.len())
        && name.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "bad name {name:?}: use short kebab-case, e.g. restart-resume"
        ))
    }
}

/// `git worktree add` of the repo containing `cwd`, at ~/.faden/workspaces/<name>.
fn worktree(cwd: &Path, name: &str, branch: &str) -> Result<PathBuf, String> {
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
            }
            Ok(o) => Err(format!(
                "git {}: {}",
                args[0],
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => Err(format!("cannot run git: {e}")),
        }
    };
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let home = std::env::home_dir().ok_or("no home dir")?;
    let path = home.join(".faden/workspaces").join(name);
    let p = path.to_str().ok_or("non-utf8 path")?;
    git(&top, &["worktree", "add", "-b", branch, p, "HEAD"])?;
    Ok(path)
}

/// The `notify_parent` tool: a note in the parent chat; `wake` also starts a parent turn.
pub fn notify_parent(d: &Daemon, chat: &str, text: &str, wake: bool) -> Result<String, String> {
    let parent = {
        let chats = d.chats.lock().unwrap();
        let c = chats.get(chat).ok_or(format!("no chat {chat}"))?;
        c.info.parent.clone().ok_or("this chat has no parent")?
    };
    record(
        d,
        &parent,
        Event::AgentNote {
            from: chat.into(),
            text: text.into(),
        },
    );
    let msg = format!("[sub-agent {chat}]: {text}");
    if wake {
        enqueue(d, &parent, random_hex(8), msg)?;
        Ok("parent woken".into())
    } else {
        let mut chats = d.chats.lock().unwrap();
        chats
            .get_mut(&parent)
            .ok_or("parent is gone")?
            .notes
            .push(msg);
        Ok("parent informed".into())
    }
}

/// Show an approval card in `chat` and wait for the human's answer. No answer means deny.
pub async fn request_approval(d: &Daemon, chat: &str, tool: String, input: Value) -> bool {
    let id = random_hex(8);
    let (tx, rx) = oneshot::channel();
    match d.chats.lock().unwrap().get_mut(chat) {
        Some(c) => c.approvals.insert(id.clone(), tx),
        None => return false,
    };
    // Also resolves the card if this future is dropped: the harness gave up on the call.
    let mut pending = Pending {
        d,
        chat,
        id: id.clone(),
        allow: false,
    };
    record(d, chat, Event::ApprovalRequested { id, tool, input });
    match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
        Ok(answer) => pending.allow = answer.unwrap_or(false),
        Err(_) => record(
            d,
            chat,
            Event::Error {
                message: "approval timed out after 10 minutes: denied".into(),
            },
        ),
    }
    pending.allow
}

struct Pending<'a> {
    d: &'a Daemon,
    chat: &'a str,
    id: String,
    allow: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.d.chats.lock().unwrap().get_mut(self.chat) {
            c.approvals.remove(&self.id);
        }
        let (id, allow) = (self.id.clone(), self.allow);
        record(self.d, self.chat, Event::ApprovalResolved { id, allow });
    }
}

/// Answer one pending approval; each id can be answered once.
fn approve(d: &Daemon, chat: &str, id: &str, allow: bool) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    let tx = c.approvals.remove(id);
    tx.and_then(|tx| tx.send(allow).ok())
        .ok_or(format!("no pending approval {id} (already answered?)"))
}

/// May `parent` get another sub-agent? Pure, so the limits are easy to test.
fn check_spawn(chats: &HashMap<&str, &ChatInfo>, parent: &str, s: &Settings) -> Result<(), String> {
    let mut depth = 1; // the new chat's level below its top-level ancestor
    let mut cur = chats.get(parent).ok_or(format!("no chat {parent}"))?;
    while let Some(up) = &cur.parent {
        depth += 1;
        cur = chats.get(up.as_str()).ok_or(format!("no chat {up}"))?;
    }
    if depth > s.max_depth {
        return Err(format!(
            "sub-agent depth limit reached (max_depth {})",
            s.max_depth
        ));
    }
    let running = chats
        .values()
        .filter(|c| c.running && c.parent.as_deref() == Some(parent))
        .count();
    if running >= s.max_subagents {
        return Err(format!(
            "{parent} already runs {running} sub-agents (max_subagents {})",
            s.max_subagents
        ));
    }
    Ok(())
}

/// Append to the chat's log and fan out, under one lock so `seq` order matches log order.
fn record(d: &Daemon, chat: &str, event: Event) {
    let mut chats = d.chats.lock().unwrap();
    let c = chats
        .get_mut(chat)
        .expect("chat exists while its runner does");
    match &event {
        // Turn start/end changes the list, so sidebars can show which chats are working.
        Event::User { .. } | Event::TurnCompleted { .. } => {
            c.info.busy = matches!(event, Event::User { .. });
            let _ = d.changed.send(());
        }
        Event::Stopped { .. } => {
            c.info.running = false;
            c.info.busy = false;
            let _ = d.changed.send(());
        }
        Event::SessionStarted { session_id } if c.info.session.as_ref() != Some(session_id) => {
            c.info.session = Some(session_id.clone());
            push(c, event);
            save(d.port, &chats);
            let _ = d.changed.send(());
            return;
        }
        _ => {}
    }
    push(c, event);
}

fn push(c: &mut Chat, event: Event) {
    c.log.push(event.clone());
    let _ = c.live.send((c.log.len() as u64, event)); // Err = nobody subscribed
}

/// One list per port, so a test daemon never touches the real one.
fn chats_path(port: u16) -> PathBuf {
    let home = std::env::home_dir().expect("home dir");
    home.join(format!(".faden/chats-{port}.json"))
}

/// Write the chat list, so the next daemon can bring every chat back.
fn save(port: u16, chats: &HashMap<String, Chat>) {
    let infos: Vec<&ChatInfo> = chats.values().map(|c| &c.info).collect();
    let json = serde_json::to_string_pretty(&infos).expect("serialize chats");
    let path = chats_path(port);
    let tmp = path.with_extension("json.tmp");
    // Write then rename, so a crash mid-write never leaves a truncated file.
    if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &path)) {
        eprintln!("faden: cannot save {}: {e}", path.display());
    }
}

/// Resume every saved chat that has a harness session, under its old id.
// ponytail: chats are never removed from the list; add archive/delete when it grows.
fn restore(d: &Daemon) -> anyhow::Result<()> {
    let text = match std::fs::read_to_string(chats_path(d.port)) {
        Ok(t) => t,
        Err(_) => return Ok(()), // first start
    };
    let infos: Vec<ChatInfo> = serde_json::from_str(&text).context("bad saved chat list")?;
    for mut info in infos.into_iter().filter(|i| i.session.is_some()) {
        info.running = true;
        info.busy = false; // a turn cut off by the restart is not running anymore
        let id = info.id.clone();
        if let Err(e) = start(d, info, false) {
            eprintln!("faden: chat {id} not restored: {e}");
        }
    }
    Ok(())
}

fn list(d: &Daemon) -> ServerMsg {
    let chats = d.chats.lock().unwrap();
    ServerMsg::Chats {
        chats: chats.values().map(|c| c.info.clone()).collect(),
    }
}

fn error(message: String) -> ServerMsg {
    ServerMsg::Error { message }
}

pub fn token_path() -> PathBuf {
    std::env::home_dir().expect("home dir").join(".faden/token")
}

fn load_or_create_token() -> anyhow::Result<String> {
    let path = token_path();
    if let Ok(token) = std::fs::read_to_string(&path) {
        return Ok(token.trim().to_string());
    }
    std::fs::create_dir_all(path.parent().expect("has parent"))?;
    let token = random_hex(16);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600) // only this user may read it
        .open(&path)
        .and_then(|mut f| f.write_all(token.as_bytes()))
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(token)
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("read /dev/urandom");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, parent: Option<&str>, running: bool) -> ChatInfo {
        ChatInfo {
            id: id.into(),
            name: id.into(),
            harness: Harness::Claude,
            session: None,
            model: None,
            permission_mode: "auto".into(),
            cwd: "/".into(),
            parent: parent.map(Into::into),
            running,
            busy: false,
        }
    }

    #[test]
    fn spawn_limits() {
        let s = Settings {
            max_subagents: 2,
            max_depth: 2,
        };
        let all = [
            info("root", None, true),
            info("a", Some("root"), true),
            info("b", Some("root"), false), // stopped: doesn't count
            info("a1", Some("a"), true),
        ];
        let chats: HashMap<&str, &ChatInfo> = all.iter().map(|c| (c.id.as_str(), c)).collect();
        assert_eq!(check_spawn(&chats, "root", &s), Ok(())); // 1 running child
        assert_eq!(check_spawn(&chats, "a", &s), Ok(())); // depth 2
        assert!(check_spawn(&chats, "a1", &s).unwrap_err().contains("depth")); // depth 3
        assert!(check_spawn(&chats, "nope", &s).is_err());
        let full = Settings {
            max_subagents: 1,
            ..s
        };
        assert!(
            check_spawn(&chats, "root", &full)
                .unwrap_err()
                .contains("max_subagents")
        );
    }

    #[tokio::test]
    async fn approval_is_answered_once() {
        let d = Daemon {
            chats: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            draining: Default::default(),
            changed: broadcast::channel(1).0,
        };
        let (live, mut events) = broadcast::channel(8);
        let chat = Chat {
            info: info("a", None, true),
            log: vec![],
            live,
            inbox: mpsc::channel(1).0,
            notes: vec![],
            approvals: HashMap::new(),
        };
        d.chats.lock().unwrap().insert("a".into(), chat);
        let human = async {
            let (_, Event::ApprovalRequested { id, .. }) = events.recv().await.unwrap() else {
                panic!("expected a request");
            };
            assert_eq!(approve(&d, "a", &id, true), Ok(()));
            assert!(approve(&d, "a", &id, false).is_err()); // already answered
            assert!(approve(&d, "a", "nope", true).is_err());
        };
        let ask = request_approval(&d, "a", "Bash".into(), Value::Null);
        let (allowed, ()) = tokio::join!(ask, human);
        assert!(allowed);
        let log = &d.chats.lock().unwrap()["a"].log;
        assert!(matches!(
            log.last(),
            Some(Event::ApprovalResolved { allow: true, .. })
        ));
    }

    #[test]
    fn only_local_origins_pass() {
        assert!(is_local_origin("http://localhost:5173"));
        assert!(is_local_origin("http://127.0.0.1:7777"));
        assert!(!is_local_origin("https://evil.example"));
        assert!(!is_local_origin("http://localhost.evil.example"));
        assert!(!is_local_origin("null"));
    }

    #[test]
    fn names() {
        assert!(check_name("restart-resume").is_ok());
        assert!(check_name("fix2").is_ok());
        for bad in ["", "Restart", "a b", "-a", "a--b", "../x", "a/b"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }
}
