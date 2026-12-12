//! `faden serve`: owns harness processes and their event logs. Clients talk to it over a
//! WebSocket on 127.0.0.1; a browser closing or a CLI exiting never touches a running agent.

use crate::event::{Event, Todo, TodoOp, Usage};
use crate::github::{self, PullRequestLookup};
use crate::invite::{self, Invite};
use crate::members::{self, Access, Member, Need, Principal, Role, Scope, Stored};
use crate::proto::{
    ChatInfo, ChatStatus, ClientMsg, HARNESS_SWITCHES, Harness, Present, ServerMsg, Turn, Upload,
    sub_agent_line,
};
use crate::tree::{Tree, Workspace, git, git_of, github_of};
use crate::trial;
use crate::{claude, codex};
use anyhow::Context;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use base64::Engine;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot};

pub const PORT: u16 = 7777;
/// An unanswered approval counts as denied after this.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(600);

/// Queued messages a chat may hold.
const QUEUE: usize = 32;

/// Sent to a chat whose turn a restart cut off.
const RESUME: &str = "[faden]: The daemon restarted during your last turn, so any running tool \
    call was interrupted. Check its state, then continue.";

/// What a chat still has to deliver; on disk so a restart loses none of it.
#[derive(Default, Serialize, Deserialize)]
struct Queue {
    /// Messages whose turn hasn't started (no `User` event yet), oldest first.
    turns: Vec<Turn>,
    /// Non-waking sub-agent notes, prepended to this chat's next message.
    notes: Vec<String>,
    /// A human edited the todo list and the agent hasn't seen it yet: its next `todos` call is
    /// refused with the current list. Cleared only by that refusal, so even an agent that
    /// ignored the note can't overwrite the edit.
    #[serde(default)]
    todos_unseen: bool,
    /// Who shared this chat when the agent was last told (`members::intro`); "" = nobody.
    #[serde(default)]
    roster: String,
}

/// How the agent's note about board edits starts; later edits append to the one note.
const TODO_NOTE: &str =
    "[faden]: the human edited your todo list (keep their changes when you next call todos): ";

struct Chat {
    info: ChatInfo,
    /// The title at the start of the in-flight request, with its own identity.
    name_request: Option<Arc<String>>,
    /// Every event, in order; an event's `seq` is its index + 1.
    // ponytail: whole log in memory and on disk, never rotated; do that when it gets big.
    log: Vec<Event>,
    /// Live fan-out to subscribers, as `(seq, event)`.
    live: broadcast::Sender<(u64, Event)>,
    /// Pinged when the runner may have a turn to take, or should stop.
    wake: Arc<tokio::sync::Notify>,
    gate: Gate,
    queue: Queue,
    /// Approvals waiting for a human, by approval id.
    approvals: HashMap<String, oneshot::Sender<Option<Value>>>,
    /// The harness's MCP credential: this chat's tools only, never the human token.
    token: String,
}

/// What the runner may take from the queue.
#[derive(Default)]
struct Gate {
    /// No more turns: the chat was archived or removed.
    closed: bool,
    /// Handed to the runner, its `User` event not logged yet: no longer editable.
    taken: Option<String>,
    /// Being edited, by how many holders; the queue waits behind it.
    held: HashMap<String, usize>,
    /// Pinged (waiters only) to stop the running turn.
    interrupt: Arc<tokio::sync::Notify>,
}

/// A chat's queue as its runner sees it: `recv` waits for the next turn, `None` means stop.
pub struct Inbox {
    d: Daemon,
    chat: String,
    wake: Arc<tokio::sync::Notify>,
}

impl Inbox {
    pub async fn recv(&mut self) -> Option<Turn> {
        loop {
            {
                let mut chats = self.d.chats.lock().unwrap();
                let c = chats.get_mut(&self.chat)?;
                if c.gate.closed {
                    return None;
                }
                // In order: a held message keeps later ones waiting too.
                if let Some(t) = c.queue.turns.first()
                    && !c.gate.held.contains_key(&t.id)
                {
                    c.gate.taken = Some(t.id.clone());
                    return Some(t.clone());
                }
            }
            // `notify_one` keeps a permit if nobody waits yet, so no wake-up is lost.
            self.wake.notified().await;
        }
    }

    /// Resolves when a human stops the running turn.
    pub async fn interrupted(&self) {
        let n = self
            .d
            .chats
            .lock()
            .unwrap()
            .get(&self.chat)
            .map(|c| c.gate.interrupt.clone());
        match n {
            Some(n) => n.notified().await,
            None => std::future::pending().await,
        }
    }
}

#[derive(Clone)]
pub struct Daemon {
    chats: Arc<Mutex<HashMap<String, Chat>>>,
    /// Repos, projects, workspaces. Never locked while `chats` is.
    tree: Arc<Mutex<Tree>>,
    pub token: Arc<String>,
    settings: Arc<Settings>,
    port: u16,
    /// Pinged when the chat list changes; every connection then pushes the new list.
    changed: broadcast::Sender<()>,
    /// Latest account usage per harness.
    usage: Arc<Mutex<Vec<Usage>>>,
    /// Latest GitHub lookup by worktree path. Never saved to disk.
    pull_requests: Arc<Mutex<HashMap<PathBuf, (Instant, PullRequestLookup)>>>,
    /// Shares, as in `members.json`. Locked after `chats` and `tree`, never before them.
    members: Arc<Mutex<Vec<Stored>>>,
    /// Chat share links, as in `invites.json`. Locked after `members`, never before.
    invites: Arc<Mutex<Vec<Invite>>>,
    /// The owner's display name.
    owner: Arc<String>,
    /// Open connections by id: who is online.
    present: Arc<Mutex<HashMap<u64, Who>>>,
    /// `(chat, name)`: someone is typing; passed on to connections that can see the chat.
    typing: broadcast::Sender<(String, String)>,
}

/// A connection's principal as of this frame.
#[derive(Clone, PartialEq)]
struct Who {
    name: String,
    /// `None` = the owner.
    share: Option<Member>,
    /// An invite link's holder (the invite's id): not the owner, though `share` is `None`.
    invite: Option<String>,
}

/// `~/.faden/settings.json`; every field optional.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Running sub-agents one chat may have at once.
    pub max_subagents: usize,
    /// Deepest level below a top-level chat (1 = children only, 2 = grandchildren too).
    pub max_depth: usize,
    /// Web UI origins allowed besides localhost, e.g. "https://box.tailnet.ts.net".
    pub allowed_origins: Vec<String>,
    /// Iroh relay URL, e.g. "https://relay.example.com" (no trailing dot: WebKit rejects it).
    /// Unset: n0's EU relay without the dot (`remote::DEFAULT_RELAY`), "for development and testing".
    pub relay: Option<String>,
    /// Serve the API over Iroh too. Off by default: with n0's public relays, the token alone
    /// would guard shell-level access from anywhere.
    // ponytail: opt-in until the self-hosted relay and device keys exist.
    pub iroh: bool,
    /// Let file previews read any file the daemon's user can, not only project folders.
    pub preview_any_file: bool,
    /// The owner's name in shared chats; defaults to $USER.
    pub name: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_subagents: 10,
            max_depth: 2,
            allowed_origins: vec![],
            relay: None,
            iroh: false,
            preview_any_file: false,
            name: None,
        }
    }
}

pub fn load_settings() -> anyhow::Result<Settings> {
    let path = std::env::home_dir()
        .context("no home dir")?
        .join(".faden/settings.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("bad {}", path.display())),
        Err(_) => Ok(Settings::default()),
    }
}

pub async fn serve(port: u16, replace: bool, detached: bool) -> anyhow::Result<()> {
    if replace && !detached {
        if crate::install::installed(port) {
            return crate::install::restart(port).await;
        }
        return detach(port);
    }
    let settings = load_settings()?;
    let owner = (settings.name.clone())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "owner".into());
    let daemon = Daemon {
        chats: Default::default(),
        tree: Arc::new(Mutex::new(load_tree(port)?)),
        token: Arc::new(load_or_create_token()?),
        settings: Arc::new(settings),
        members: Arc::new(Mutex::new(load_members(port)?)),
        invites: Arc::new(Mutex::new(load_invites(port)?)),
        owner: Arc::new(owner),
        present: Default::default(),
        typing: broadcast::channel(64).0,
        port,
        changed: broadcast::channel(16).0,
        usage: Default::default(),
        pull_requests: Default::default(),
    };
    let app = Router::new()
        .route("/", get(upgrade))
        .route("/mcp/{chat}", post(crate::mcp::handle))
        .with_state(daemon.clone());
    let listener = bind(port, replace).await?;
    // After binding: the old daemon, holding the same Iroh key, is gone. No `/mcp` remotely.
    // Members may come this way too; a drive member is not sandboxed (see README).
    #[cfg(feature = "iroh")]
    if daemon.settings.iroh {
        crate::remote::listen(
            port,
            daemon.settings.relay.clone(),
            Router::new()
                .route("/", get(upgrade))
                .with_state(daemon.clone()),
        );
    }
    // Old harness credentials: dead with the old daemon, rewritten for every chat started.
    let _ = std::fs::remove_dir_all(state_dir(port).join("mcp"));
    for sub in ["events", "queue", "mcp"] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700) // transcripts: only this user may read them
            .create(state_dir(port).join(sub))?;
    }
    sweep(port); // after binding: no live daemon owns this port's harnesses
    restore(&daemon)?; // after binding: a second daemon must not start the same agents
    tokio::spawn(discover(daemon.clone()));
    std::thread::spawn({
        let d = daemon.clone();
        move || untry_merged(&d)
    });
    tokio::spawn(refresh_pull_requests(daemon.clone()));
    // Counts aren't stored: fill them once now, then after each turn.
    let ids: Vec<String> = (daemon.chats.lock().unwrap().values())
        .filter(|c| !c.info.archived)
        .map(|c| c.info.id.clone())
        .collect();
    for id in ids {
        refresh_diff(&daemon, &id);
    }
    std::thread::spawn({
        let d = daemon.clone();
        move || auto_update(&d)
    });
    eprintln!("faden: listening on ws://127.0.0.1:{port}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Rerun `serve --replace` in its own process group, logging to a file, and return. Once we
/// exit it is orphaned, so stopping the caller (often a harness of the daemon being replaced)
/// cannot take it down.
fn detach(port: u16) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let dir = state_dir(port);
    std::fs::create_dir_all(&dir)?;
    let log_path = dir.join("daemon.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .arg("--detached")
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    eprintln!(
        "faden: replacing in the background (pid {}), log: {}",
        child.id(),
        log_path.display()
    );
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
                    eprintln!("faden: waiting for the running daemon to exit…");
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

/// Stop every harness, then exit. The log and queue are already on disk.
fn shutdown(d: Daemon) {
    // Before the lock: closing needs the runtime's workers, and they block on `chats`.
    #[cfg(feature = "iroh")]
    crate::remote::close();
    let _chats = d.chats.lock().unwrap(); // held until exit: the dying harnesses record nothing
    // SIGTERM, not kill: a harness then stops its running tools too. Left alone, it would
    // finish its turn beside the resumed one.
    let _ = std::process::Command::new("pkill")
        .args(["-TERM", "-P", &std::process::id().to_string()])
        .status();
    // ponytail: fixed grace period; poll the children if a harness needs longer.
    std::thread::sleep(std::time::Duration::from_secs(1));
    eprintln!("faden: exiting for the new daemon");
    std::process::exit(0);
}

/// Pull and rebuild the daemon's own checkout every 10 minutes; once rebuilt, restart into the
/// new binary when no turn is running. An outdated daemon rejects newer clients' messages.
fn auto_update(d: &Daemon) {
    loop {
        std::thread::sleep(Duration::from_secs(600));
        match crate::version::update() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                eprintln!("faden: auto-update: {e}");
                continue;
            }
        }
        while d.chats.lock().unwrap().values().any(|c| c.info.busy) {
            std::thread::sleep(Duration::from_secs(10));
        }
        eprintln!("faden: auto-update: restarting into the new build");
        // `serve --replace` asks this daemon to exit, under launchd or detached alike.
        let restart = std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe)
                .args(["--port", &d.port.to_string(), "serve", "--replace"])
                .status()
        });
        if let Err(e) = restart {
            eprintln!("faden: auto-update: {e}");
        }
    }
}

/// Stop harnesses a killed daemon left behind; they would work on beside the resumed ones.
/// Claude's argv names its MCP config under this port's state dir. Codex needs none: it exits
/// when stdin closes.
fn sweep(port: u16) {
    let pattern = format!(r"--mcp-config .*/\.faden/{port}/mcp/");
    let found = std::process::Command::new("pkill")
        .args(["-TERM", "-f", "--", &pattern])
        .status()
        .is_ok_and(|s| s.success());
    if found {
        eprintln!("faden: stopped harnesses left by the last daemon");
        std::thread::sleep(Duration::from_secs(1)); // same grace as `shutdown`
    }
}

#[derive(Deserialize)]
struct Auth {
    token: Option<String>,
}

/// The subprotocol clients offer next to their token; the daemon picks it.
pub const PROTOCOL: &str = "faden";

async fn upgrade(
    State(d): State<Daemon>,
    Query(auth): Query<Auth>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let hashes: Vec<(String, String)> = (d.members.lock().unwrap().iter())
        .map(|m| (m.id.clone(), m.token_sha256.clone()))
        .collect();
    upgrade_as(d, auth, headers, ws, hashes)
}

fn upgrade_as(
    d: Daemon,
    auth: Auth,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    hashes: Vec<(String, String)>,
) -> Result<Response, StatusCode> {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let now = invite::now();
    let invites: Vec<(String, String)> = (d.invites.lock().unwrap().iter())
        .filter(|i| i.live(now))
        .map(|i| (i.id.clone(), i.secret_sha256.clone()))
        .collect();
    let principal = gate(
        &d.token,
        &hashes,
        &invites,
        auth.token.as_deref(),
        header("sec-websocket-protocol"),
        header("origin"),
        &d.settings.allowed_origins,
    )?;
    let ws = ws.protocols([PROTOCOL]);
    Ok(ws.on_upgrade(move |socket| connection(socket, d, principal)))
}

/// The human token, offered as a subprotocol (`faden, <token>`) so it stays out of URLs, which
/// proxies and browser history keep; and no cross-site browser pages (a website can reach
/// localhost) unless its origin is in `allowed_origins`.
// ponytail: `?token=` still accepted so a new `serve --replace` can stop an old daemon; drop it
// once no daemon predates the subprotocol.
/// A member's token works the same way; `members` holds `(id, sha256 of token)`. An `inv_`
/// secret matches only `invites` (the unexpired ones, same shape): it is no member's token.
fn gate(
    token: &str,
    members: &[(String, String)],
    invites: &[(String, String)],
    query: Option<&str>,
    protocols: Option<&str>,
    origin: Option<&str>,
    allowed: &[String],
) -> Result<Principal, StatusCode> {
    let offered: Vec<&str> = query
        .into_iter()
        .chain(protocols.unwrap_or_default().split(',').map(str::trim))
        .collect();
    let principal = match offered.iter().any(|t| same(t, token)) {
        true => Principal::Owner,
        false => offered
            .iter()
            .filter(|t| **t != PROTOCOL)
            .find_map(|t| {
                let hash = members::sha256_hex(t);
                let find = |all: &[(String, String)]| {
                    (all.iter().find(|(_, h)| same(h, &hash))).map(|(id, _)| id.clone())
                };
                match t.starts_with(invite::PREFIX) {
                    true => find(invites).map(Principal::Invite),
                    false => find(members).map(Principal::Member),
                }
            })
            .ok_or(StatusCode::UNAUTHORIZED)?,
    };
    match origin {
        Some(o) if !is_local_origin(o) && !allowed.iter().any(|a| a == o) => {
            Err(StatusCode::FORBIDDEN)
        }
        _ => Ok(principal),
    }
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
async fn connection(mut socket: WebSocket, d: Daemon, principal: Principal) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let conn = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // ponytail: unbounded; a stalled client buffers in memory. Bound it if that shows up.
    let (out, mut out_rx) = mpsc::unbounded_channel::<ServerMsg>();
    let mut holds = vec![];
    // Chats this connection streams, to drop it if one stops being shared with it.
    let mut subscribed: HashSet<String> = HashSet::new();
    let Some(mut who) = resolve(&d, &principal) else {
        return;
    };
    // A guest holding an invite is not online yet: all they get is what the page shows.
    if let Some(id) = &who.invite {
        let _ = out.send(invite_offer(&d, id));
    } else {
        d.present.lock().unwrap().insert(conn, who.clone());
        let _ = d.changed.send(()); // everyone's online list
    }
    // The sign-in in progress, if any; a new `Join` replaces it.
    let mut joining: Option<tokio::task::JoinHandle<()>> = None;
    // Subscribed after: a CLI's first reply must not be a list pushed for its own arrival.
    let mut changed = d.changed.subscribe();
    let mut typing = d.typing.subscribe();
    loop {
        tokio::select! {
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(text))) => {
                    // Rights are looked up again for every frame: a kick or role change acts now.
                    let Some(now) = resolve(&d, &principal) else {
                        let _ = socket.send(Message::Text(kicked(&principal).into())).await;
                        break;
                    };
                    who = now;
                    let reply = match serde_json::from_str::<ClientMsg>(&text) {
                        Ok(msg) => match check(&d, &who, &msg) {
                            Err(e) => Some(error(e)),
                            Ok(()) if matches!(msg, ClientMsg::Join) => {
                                // `check` let only an invite through.
                                let id = who.invite.clone().unwrap_or_default();
                                // ponytail: one sign-in per connection, not per daemon; GitHub
                                // rate-limits the rest.
                                let flow = tokio::spawn(join(d.clone(), id, out.clone()));
                                if let Some(old) = joining.replace(flow) {
                                    old.abort();
                                }
                                None
                            }
                            Ok(()) => {
                                if let ClientMsg::Subscribe { chat, .. } = &msg {
                                    subscribed.insert(chat.clone());
                                }
                                frame(&d, &who, msg, &out, &mut holds).await
                            }
                        },
                        Err(e) => Some(error(format!("bad message: {e}"))),
                    };
                    if let Some(reply) = reply {
                        let _ = out.send(reply);
                    }
                }
                Some(Ok(_)) => {} // ping, pong, binary
                _ => break,       // closed or broken
            },
            res = changed.recv() => {
                // Lagged still means "something changed"; Closed can't happen while we run.
                if !matches!(res, Err(broadcast::error::RecvError::Closed)) {
                    let Some(now) = resolve(&d, &principal) else {
                        let _ = socket.send(Message::Text(kicked(&principal).into())).await;
                        break; // kicked: our `forward` tasks end with `out`
                    };
                    who = now;
                    if who.invite.is_some() {
                        continue; // nothing to push to a guest
                    }
                    // Unshared under us (detached, moved): close; the client resubscribes
                    // to what it still may see.
                    if subscribed.iter().any(|c| access(&d, &who, c) == Access::None) {
                        break;
                    }
                    // Demoted to watch: let go of the messages it was editing.
                    if who.share.as_ref().is_some_and(|m| m.role == Role::Watch) {
                        for (chat, id) in holds.drain(..) {
                            let _ = edit(&d, None, &chat, &id, None);
                        }
                    }
                    d.present.lock().unwrap().insert(conn, who.clone());
                    let _ = out.send(list(&d, &who));
                }
            }
            Ok((chat, name)) = typing.recv() => {
                if name != who.name && access(&d, &who, &chat) != Access::None {
                    let _ = out.send(ServerMsg::Typing { chat, name });
                }
            }
            Some(msg) = out_rx.recv() => {
                let text = serde_json::to_string(&msg).expect("serialize");
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        }
    }
    if let Some(flow) = joining {
        flow.abort(); // kills its curl too
    }
    // An editor that went away must not leave its messages stuck.
    for (chat, id) in holds {
        let _ = edit(&d, None, &chat, &id, None);
    }
    if d.present.lock().unwrap().remove(&conn).is_some() {
        let _ = d.changed.send(());
    }
}

fn kicked(p: &Principal) -> String {
    let why = match p {
        Principal::Invite(_) => "this invite expired or was revoked",
        _ => "you were removed from this machine's shares",
    };
    serde_json::to_string(&error(why.into())).unwrap()
}

/// The principal's name and share right now; `None` once a member was kicked.
fn resolve(d: &Daemon, p: &Principal) -> Option<Who> {
    match p {
        Principal::Owner => Some(Who {
            name: d.owner.to_string(),
            share: None,
            invite: None,
        }),
        Principal::Invite(id) => {
            let now = invite::now();
            (d.invites.lock().unwrap().iter())
                .any(|i| i.id == *id && i.live(now))
                .then(|| Who {
                    name: "guest".into(),
                    share: None,
                    invite: Some(id.clone()),
                })
        }
        Principal::Member(id) => d
            .members
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.id == *id)
            .map(|m| Who {
                name: m.member.name.clone(),
                share: Some(m.member.clone()),
                invite: None,
            }),
    }
}

/// What `who` may do in `chat`.
fn access(d: &Daemon, who: &Who, chat: &str) -> Access {
    if who.invite.is_some() {
        return Access::None;
    }
    let Some(share) = &who.share else {
        return Access::Owner;
    };
    let placed = members::placement(d.chats.lock().unwrap().values().map(|c| &c.info));
    match members::can_see(&share.scope, &d.tree.lock().unwrap(), &placed, chat) {
        true => Access::Role(share.role),
        false => Access::None,
    }
}

/// The role check every frame passes first (table in `members::need`).
fn check(d: &Daemon, who: &Who, msg: &ClientMsg) -> Result<(), String> {
    let need = members::need(msg);
    let access = match &need {
        _ if who.invite.is_some() => Access::Invite,
        Need::Watch(chat) | Need::Drive(chat) => access(d, who, chat),
        _ if who.share.is_none() => Access::Owner,
        _ => Access::None,
    };
    if members::permit(&need, access) {
        return Ok(());
    }
    Err(match (need, access) {
        // Same as a missing chat, so members can't probe for others' chats.
        (Need::Watch(chat) | Need::Drive(chat), Access::None) => format!("no chat {chat}"),
        (Need::Join, _) => "only an invite link can sign in".into(),
        (_, Access::Invite) => "sign in with GitHub first".into(),
        (Need::Drive(_), _) => "watch members can't send or act in this chat".into(),
        _ => "only the owner can do that".into(),
    })
}

/// One permitted frame.
async fn frame(
    d: &Daemon,
    who: &Who,
    msg: ClientMsg,
    out: &mpsc::UnboundedSender<ServerMsg>,
    holds: &mut Vec<(String, String)>,
) -> Option<ServerMsg> {
    let key = match &msg {
        ClientMsg::Hold { chat, id }
        | ClientMsg::Edit { chat, id, .. }
        | ClientMsg::Unqueue { chat, id } => Some((chat.clone(), id.clone())),
        _ => None,
    };
    let is_hold = matches!(msg, ClientMsg::Hold { .. });
    // Wait for the old terminal runner to stop before starting ours.
    let ended = match &msg {
        ClientMsg::TakeOver { chat, force: true } => end_terminal(d, chat).await,
        _ => Ok(()),
    };
    let reply = match ended {
        Ok(()) => handle(d, who, msg, out),
        Err(e) => Some(error(e)),
    };
    // What this connection still holds, to let go of when it ends.
    if let Some(k) = key {
        if is_hold && reply.is_none() {
            holds.push(k);
        } else if let Some(i) = holds.iter().position(|h| *h == k) {
            holds.remove(i);
        }
    }
    reply
}

fn handle(
    d: &Daemon,
    who: &Who,
    msg: ClientMsg,
    out: &mpsc::UnboundedSender<ServerMsg>,
) -> Option<ServerMsg> {
    // A member's name, for author checks; `None` = the owner.
    let member = who.share.as_ref().map(|m| m.name.as_str());
    match msg {
        ClientMsg::Create {
            harness,
            name,
            session,
            model,
            permission_mode,
            cwd,
            workspace,
            parent,
            watch,
        } => Some(
            match create(
                d,
                harness,
                name,
                session,
                model,
                permission_mode,
                cwd,
                workspace,
                parent,
                watch,
            ) {
                Ok(chat) => ServerMsg::Created { chat },
                Err(message) => error(message),
            },
        ),
        ClientMsg::List => Some(list(d, who)),
        ClientMsg::AddRepo { path } => {
            Some(add_repo(d, &path).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::SetProjectDisabled { project, disabled } => {
            let mut tree = d.tree.lock().unwrap();
            let Some(p) = tree.projects.iter_mut().find(|p| p.id == project) else {
                return Some(error(format!("no project {project}")));
            };
            p.disabled = disabled;
            save_tree(d.port, &tree);
            drop(tree);
            let _ = d.changed.send(());
            Some(list(d, who))
        }
        ClientMsg::ProjectIcon { project } => {
            // A member sees the icons of the projects in their cut of the tree.
            let tree = d.tree.lock().unwrap().clone();
            let visible = match &who.share {
                None => &tree,
                Some(share) => {
                    let chats: Vec<_> = (d.chats.lock().unwrap().values())
                        .map(|c| c.info.clone())
                        .collect();
                    let placed = members::placement(&chats);
                    let seen: Vec<_> = (chats.iter())
                        .filter(|c| members::can_see(&share.scope, &tree, &placed, &c.id))
                        .cloned()
                        .collect();
                    &members::cut_tree(&tree, &share.scope, &seen)
                }
            };
            let paths = visible
                .projects
                .iter()
                .any(|p| p.id == project)
                .then(|| visible.repo_paths(&project));
            let Some(paths) = paths else {
                return Some(error(format!("no project {project}")));
            };
            let out = out.clone();
            tokio::task::spawn_blocking(move || {
                let icon = project_icon(&project, &paths);
                let _ = out.send(ServerMsg::ProjectIcon { project, icon });
            });
            None
        }
        ClientMsg::NewWorkspace {
            project,
            name,
            harness,
        } => Some(match new_workspace(d, &project, &name, harness) {
            Ok(chat) => ServerMsg::Created { chat },
            Err(message) => error(message),
        }),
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
        ClientMsg::ReadFile { chat, id, path } => {
            let cwd = d
                .chats
                .lock()
                .unwrap()
                .get(&chat)
                .map(|c| c.info.cwd.clone());
            let Some(cwd) = cwd else {
                return Some(ServerMsg::FilePreview {
                    id,
                    result: Err(format!("no chat {chat}")),
                });
            };
            // Project folders only by default, so a leaked token can't read ~/.ssh through previews.
            // Members: only this chat's folder and files, whatever the setting.
            let roots = match member {
                Some(_) => Some(vec![cwd.clone(), attachments(d, &chat)]),
                None => (!d.settings.preview_any_file).then(|| {
                    let t = d.tree.lock().unwrap();
                    let repos = t.repos.iter().map(|r| r.path.clone());
                    let workspaces = t.workspaces.iter().map(|w| w.path.clone());
                    // Files dropped into this chat, so their listed paths preview too.
                    let dropped = attachments(d, &chat);
                    repos.chain(workspaces).chain([dropped]).collect()
                }),
            };
            let out = out.clone();
            tokio::task::spawn_blocking(move || {
                let result = preview_file(&cwd.join(expand(&path)), roots);
                let _ = out.send(ServerMsg::FilePreview { id, result });
            });
            None
        }
        ClientMsg::Diff { chat, id, file } => {
            let Some((dir, branched)) = diff_target(d, &chat) else {
                let result = Err(format!("no chat {chat}"));
                return Some(ServerMsg::Diff { id, result });
            };
            let (d, out) = (d.clone(), out.clone());
            tokio::task::spawn_blocking(move || {
                let result = crate::diff::view(&dir, branched, file.as_deref());
                // The panel opened: bring the sidebar's numbers up to date too.
                if crate::diff::refresh(&chat, &dir, branched) {
                    let _ = d.changed.send(());
                }
                let _ = out.send(ServerMsg::Diff { id, result });
            });
            None
        }
        ClientMsg::Approve {
            chat,
            id,
            allow,
            answers,
        } => approve(d, &chat, &id, allow.then_some(answers))
            .err()
            .map(error),
        ClientMsg::Shutdown => {
            let d = d.clone();
            std::thread::spawn(|| shutdown(d));
            None
        }
        ClientMsg::Send {
            chat,
            id,
            text,
            files,
        } => {
            // Everyone in a shared chat is named, the owner too: unnamed lines would be
            // ambiguous to the agent. An unshared chat's prompts stay as they were.
            let sharers = sharers(d, &chat);
            let by = (member.is_some() || !sharers.is_empty()).then(|| who.name.clone());
            let intro = members::intro(&d.owner, &sharers).unwrap_or_default();
            attach(d, &chat, text, files)
                .and_then(|text| {
                    let turn = Turn {
                        id,
                        text,
                        by,
                        ..Default::default()
                    };
                    enqueue_shared(d, &chat, turn, Some(intro))
                })
                .err()
                .map(error)
        }
        ClientMsg::Archive { chat, force } => {
            Some(archive(d, &chat, force).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::Detach { chat } => {
            Some(detach_chat(d, &chat).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::Rename { chat, name } => {
            Some(set_name(d, &chat, &name).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::RefreshName { chat } => refresh_name(d, &chat, out).err().map(error),
        ClientMsg::SetStatus { chat, status } => Some(
            set_status(d, &chat, StatusUpdate::Override(status))
                .map_or_else(error, |_| ServerMsg::StatusSet { chat }),
        ),
        ClientMsg::Try { workspace } => {
            Some(try_on_main(d, &workspace, false).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::DeleteWorkspace { workspace } => {
            Some(delete_workspace(d, &workspace).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::Unarchive { chat } => unarchive(d, &chat).err().map(error),
        // `force` was handled in `connection`, before this.
        ClientMsg::TakeOver { chat, .. } => take_over(d, &chat, false).err().map(error),
        ClientMsg::ForkConductor { chat } => Some(match fork_conductor(d, &chat) {
            Ok(chat) => ServerMsg::Created { chat },
            Err(message) => error(message),
        }),
        ClientMsg::ConductorHandoff {
            chat,
            cancel,
            reveal,
        } => {
            if let Err(message) = conductor_handoff(d, &chat, cancel) {
                return Some(error(message));
            }
            if reveal && !cancel {
                return handle(d, who, ClientMsg::Reveal { chat }, out);
            }
            None
        }
        ClientMsg::SwitchHarness { chat, harness } => {
            switch_harness(d, &chat, harness).err().map(error)
        }
        ClientMsg::Reveal { chat } => {
            let info = d.chats.lock().unwrap().get(&chat).map(|c| c.info.clone());
            match info {
                Some(i) if i.watch => {
                    let session = i.session.unwrap_or_default();
                    // osascript and `open` can take a moment; keep the connection loop free.
                    let out = out.clone();
                    tokio::task::spawn_blocking(move || {
                        let res = match i.conductor {
                            true => crate::conductor::reveal(&session),
                            false => claude::reveal(i.harness, &session, &i.cwd),
                        };
                        if let Err(e) = res {
                            let _ = out.send(error(format!("{e:#}")));
                        }
                    });
                    None
                }
                Some(_) => Some(error(format!("chat {chat} is not a terminal mirror"))),
                None => Some(error(format!("no chat {chat}"))),
            }
        }
        // Recorded per connection in `connection`, which releases them when it ends.
        ClientMsg::Hold { chat, id } => hold(d, member, &chat, &id).err().map(error),
        ClientMsg::Edit { chat, id, text } => edit(d, member, &chat, &id, text).err().map(error),
        ClientMsg::Unqueue { chat, id } => unqueue(d, member, &chat, &id).err().map(error),
        ClientMsg::Typing { chat } => {
            let _ = d.typing.send((chat, who.name.clone()));
            None
        }
        ClientMsg::AddMember { name, role, scope } => {
            Some(match add_member(d, name, role, scope) {
                Ok((name, token)) => {
                    let link = invite_link(d, &name, &token);
                    ServerMsg::MemberAdded { name, token, link }
                }
                Err(e) => error(e),
            })
        }
        ClientMsg::SetMember { name, role } => {
            Some(set_member(d, &name, role).map_or_else(error, |_| list(d, who)))
        }
        ClientMsg::CreateInvite { chat, role } => Some(match create_invite(d, chat, role) {
            Ok((chat, link)) => ServerMsg::InviteCreated { chat, link },
            Err(e) => error(e),
        }),
        ClientMsg::RevokeInvite { chat } => {
            d.invites.lock().unwrap().retain(|i| i.chat != chat);
            save_invites(d);
            let _ = d.changed.send(()); // guests holding one are closed
            None
        }
        // Run by `connection`, which owns the sign-in task.
        ClientMsg::Join => Some(error("only an invite link can sign in".into())),
        ClientMsg::Interrupt { chat } => interrupt(d, &chat).err().map(error),
        ClientMsg::EditTodo { chat, op } => edit_todo(d, &chat, &op).err().map(error),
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
    workspace: Option<String>,
    parent: Option<String>,
    watch: bool,
) -> Result<ChatInfo, String> {
    if watch && session.is_none() {
        return Err("watch needs a session".into());
    }
    let cwd = match &workspace {
        Some(w) => d
            .tree
            .lock()
            .unwrap()
            .workspace(w)
            .ok_or(format!("no workspace {w}"))?
            .path
            .clone(),
        None => expand(&cwd),
    };
    // Clients may be browsers that can't resolve paths: insist on an existing absolute folder.
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(format!(
            "no such folder {} (use an absolute path)",
            cwd.display()
        ));
    }
    let auto_name = name.trim().is_empty();
    let name = match name.trim() {
        "" => ship_name(&d.chats.lock().unwrap()),
        n => n.to_string(),
    };
    let workspace = match workspace {
        Some(w) => Some(w),
        None => place(d, &cwd, parent.as_deref()),
    };
    let info = ChatInfo {
        id: random_hex(4),
        name,
        harness,
        switching: None,
        session,
        fork_from: None,
        model,
        permission_mode,
        cwd,
        workspace,
        parent,
        status: None,
        status_override: None,
        running: true,
        busy: false,
        waiting: false,
        archived: false,
        auto_name,
        watch,
        conductor: false,
        handoff: false,
        todos: vec![],
        commands: vec![],
    };
    start(d, info, Start::New)
}

#[derive(Clone, Copy)]
enum Start {
    New,
    Restore,
    Follow { conductor: bool },
    TakeOver { handoff: bool },
}

fn start(d: &Daemon, mut info: ChatInfo, mode: Start) -> Result<ChatInfo, String> {
    // Both discovery and clients can transition a stopped mirror. Hold the lock from the
    // eligibility check through replacement so neither can start over the other's harness.
    let mut replacing = matches!(mode, Start::Follow { .. } | Start::TakeOver { .. })
        .then(|| d.chats.lock().unwrap());
    let mut previous_live = None;
    let mut previous_log = None;
    if let Some(chats) = &replacing {
        let current = chats.get(&info.id).ok_or(format!("no chat {}", info.id))?;
        info = current.info.clone();
        if !info.watch || info.archived {
            return Ok(info);
        }
        match mode {
            Start::Follow { conductor } if !info.running => info.conductor = conductor,
            Start::Follow { .. } => return Ok(info),
            Start::TakeOver { handoff } => {
                if handoff && !info.handoff {
                    return Ok(info);
                }
                if info.running {
                    return Err(format!(
                        "chat {} is still open in its terminal or Conductor; close it there first",
                        info.id
                    ));
                }
                if !info.cwd.is_dir() {
                    return Err(format!("folder {} is gone", info.cwd.display()));
                }
                // A terminal closed before its first message left nothing to resume: start fresh.
                if let Some(s) = &info.session
                    && match info.harness {
                        Harness::Claude => claude::transcript(s).is_err(),
                        Harness::Codex => codex::rollout(s).is_err(),
                    }
                {
                    info.session = None;
                }
                info.watch = false;
                info.conductor = false;
                info.handoff = false;
                info.waiting = false;
                previous_live = Some((current.live.clone(), current.log.len()));
                previous_log = Some(current.log.clone());
            }
            _ => unreachable!(),
        }
        info.running = true;
    }
    let ChatInfo {
        id,
        harness,
        session,
        fork_from,
        parent,
        ..
    } = info.clone();
    let events = events_path(d.port, &id);
    // A mirror rebuilds its log from the transcript on every start: that is its source of truth.
    if info.watch {
        let _ = std::fs::remove_file(&events);
    }
    let saved = match info.watch {
        true => Some(vec![]),
        false => previous_log.or_else(|| load_log(&events)),
    };
    let mut log = saved.unwrap_or_else(|| {
        // No log yet: a resumed chat starts with the session's past turns.
        let mut log = match session.as_ref().or(fork_from.as_ref()) {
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
        // Transcripts don't mark the end of a turn; don't mistake one for an interrupted turn.
        if busy(&log) {
            log.push(Event::TurnCompleted { usage: None });
        }
        log.iter().for_each(|e| append(&events, e));
        log
    });
    if !info.watch && info.status.is_none() {
        info.status = Some(if log.iter().any(|e| matches!(e, Event::User { .. })) {
            ChatStatus::InProgress
        } else {
            ChatStatus::Backlog
        });
    }
    // Nobody waits for these answers anymore; the resumed agent asks again if it needs to.
    for request in unresolved(&log) {
        let lost = [
            Event::ApprovalResolved {
                id: request,
                allow: false,
            },
            Event::Error {
                message: "approval lost in daemon restart".into(),
            },
        ];
        lost.iter().for_each(|e| append(&events, e));
        log.extend(lost);
    }
    // The daemon may have restarted while the source runner was shutting down.
    if let Some(target) = info.switching.filter(|target| *target != info.harness) {
        let event = apply_handoff(&mut info, target);
        if log.last() != Some(&event) {
            append(&events, &event);
            log.push(event);
        }
    }
    let mut queue = load_queue(&queue_path(d.port, &id));
    if busy(&log) {
        let error = Event::Error {
            message: "daemon restarted mid-turn; resuming".into(),
        };
        append(&events, &error);
        // Without a session the harness remembers nothing: send the message itself again.
        let resend = match &info.session {
            Some(_) => Some(Turn {
                text: RESUME.to_string(),
                ..Default::default()
            }),
            // ponytail: any notes that went with it are not resent; they are still in the log.
            None => log.iter().rev().find_map(|e| match e {
                Event::User {
                    text,
                    from,
                    attention,
                    by,
                    ..
                } => Some(Turn {
                    text: text.clone(),
                    from: from.clone(),
                    attention: *attention,
                    by: by.clone(),
                    ..Default::default()
                }),
                _ => None,
            }),
        };
        log.push(error);
        // A second restart before the turn started finds it queued already.
        if let Some(mut turn) = resend
            && queue.turns.first().is_none_or(|t| t.text != turn.text)
        {
            turn.id = random_hex(8);
            queue.turns.insert(0, turn);
            save_queue(&queue_path(d.port, &id), &queue);
        }
    }
    let wake = Arc::new(tokio::sync::Notify::new());
    let live = previous_live
        .as_ref()
        .map_or_else(|| broadcast::channel(256).0, |(live, _)| live.clone());
    let chat = Chat {
        info: info.clone(),
        name_request: None,
        log,
        live,
        wake: wake.clone(),
        gate: Gate::default(),
        queue,
        approvals: HashMap::new(),
        token: random_hex(16), // new per start: the old harness died with the old daemon
    };
    {
        // Check and insert under one lock, so two spawns at once can't both pass the limit.
        let mut chats = replacing.take().unwrap_or_else(|| d.chats.lock().unwrap());
        if let (Some(p), Start::New) = (&parent, mode) {
            let infos: HashMap<&str, &ChatInfo> =
                chats.iter().map(|(k, c)| (k.as_str(), &c.info)).collect();
            check_spawn(&infos, p, info.harness, &d.settings)?;
        }
        if let Some((live, previous_len)) = previous_live {
            for (index, event) in chat.log.iter().enumerate().skip(previous_len) {
                let _ = live.send((index as u64 + 1, event.clone()));
            }
        }
        chats.insert(id.clone(), chat);
        if !matches!(mode, Start::Restore) {
            save(d.port, &chats);
        }
        if !info.archived {
            launch(d, &chats[&id]);
        }
        let _ = d.changed.send(());
    }
    Ok(info)
}

fn launch(d: &Daemon, chat: &Chat) {
    let ChatInfo {
        id,
        harness,
        session,
        switching,
        fork_from,
        model,
        permission_mode,
        cwd,
        watch,
        workspace,
        ..
    } = chat.info.clone();
    let instructions = workspace
        .and_then(|id| d.tree.lock().unwrap().workspace(&id).cloned())
        .and_then(|w| workspace_prompt(&w));
    let history = (session.is_none() && switching == Some(harness))
        .then(|| crate::handoff::transcript(&chat.log));
    let inbox_rx = Inbox {
        d: d.clone(),
        chat: id.clone(),
        wake: chat.wake.clone(),
    };

    let token = chat.token.clone();
    let mcp = format!("http://127.0.0.1:{}/mcp/{id}?token={token}", d.port);
    let mcp_file = state_dir(d.port).join(format!("mcp/{id}.json"));
    let d = d.clone();
    tokio::spawn(async move {
        // Owns its handles: a borrowing async closure would make this task non-`Send`.
        let ask = {
            let (d, id) = (d.clone(), id.clone());
            move |tool, input| {
                let (d, id) = (d.clone(), id.clone());
                async move { request_approval(&d, &id, tool, input).await.is_some() }
            }
        };
        let emit = |ev| record(&d, &id, ev);
        // Spawning in a missing folder fails as "No such file", which reads like a missing harness.
        let res = match harness {
            _ if watch => {
                let s = session.unwrap_or_default();
                match harness {
                    Harness::Claude => {
                        claude::mirror(
                            || claude::transcript(&s).ok(),
                            claude::history_from,
                            inbox_rx,
                            emit,
                        )
                        .await
                    }
                    Harness::Codex => {
                        claude::mirror(
                            || codex::rollout(&s).ok(),
                            codex::history_from,
                            inbox_rx,
                            emit,
                        )
                        .await
                    }
                }
            }
            _ if !cwd.is_dir() => Err(anyhow::anyhow!("folder {} is gone", cwd.display())),
            Harness::Claude => {
                claude::run(
                    session.or_else(|| fork_from.clone()),
                    fork_from.is_some(),
                    history,
                    model,
                    permission_mode,
                    cwd,
                    mcp,
                    &mcp_file,
                    instructions,
                    inbox_rx,
                    emit,
                )
                .await
            }
            Harness::Codex => {
                codex::run(
                    session.or_else(|| fork_from.clone()),
                    fork_from.is_some(),
                    history.unwrap_or_default(),
                    model,
                    cwd,
                    mcp,
                    instructions,
                    inbox_rx,
                    emit,
                    ask,
                )
                .await
            }
        };
        runner_stopped(&d, &id, &token, res.err().map(|e| format!("{e:#}")));
    });
}

/// What a worktree chat's agent is told about where it works; none for a main checkout.
fn workspace_prompt(w: &Workspace) -> Option<String> {
    Some(format!(
        "You are in a Faden workspace: worktree {}, branch {}. Do all work and commits here on this branch; don't create other worktrees or branches. Faden shows this branch's PR and merge status.",
        w.path.display(),
        w.branch.as_ref()?
    ))
}

fn apply_handoff(info: &mut ChatInfo, target: Harness) -> Event {
    let from = std::mem::replace(&mut info.harness, target);
    info.session = None;
    info.fork_from = None; // a fork's source session belongs to the previous harness
    info.model = None; // model names belong to the previous harness
    info.commands.clear();
    info.busy = false;
    info.running = true;
    Event::HarnessChanged { from, to: target }
}

fn launch_handoff(d: &Daemon, c: &mut Chat, target: Harness) {
    if c.info.harness != target {
        let event = apply_handoff(&mut c.info, target);
        push(d.port, c, event);
    }
    c.info.running = true;
    c.gate.closed = false;
    c.token = random_hex(16);
    launch(d, c);
}

fn switch_harness(d: &Daemon, id: &str, target: Harness) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(id).ok_or(format!("no chat {id}"))?;
    if c.info.watch || c.info.archived {
        return Err("only active chats managed by Faden can switch harnesses".into());
    }
    if c.info.switching.is_some() {
        if c.info.running || c.info.switching != Some(target) {
            return Err("a harness switch is already pending".into());
        }
    } else if !HARNESS_SWITCHES
        .iter()
        .any(|route| route.from == c.info.harness && route.to == target)
    {
        return Err("this harness switch is unsupported".into());
    }
    if c.info.busy || c.info.waiting || c.gate.taken.is_some() {
        return Err("wait for the current turn to finish before switching harnesses".into());
    }
    c.info.switching = Some(target);
    if c.info.running {
        c.gate.closed = true;
        c.wake.notify_one();
    } else {
        launch_handoff(d, c, target);
    }
    save(d.port, &chats);
    let _ = d.changed.send(());
    Ok(())
}

fn runner_stopped(d: &Daemon, id: &str, token: &str, error: Option<String>) {
    let report_to_parent = {
        let mut chats = d.chats.lock().unwrap();
        let Some(c) = chats.get_mut(id) else { return };
        if c.token != token {
            return; // the chat has already been restarted
        }
        if let Some(target) = c.info.switching.filter(|target| *target != c.info.harness) {
            launch_handoff(d, c, target);
            save(d.port, &chats);
            let _ = d.changed.send(());
            return;
        }
        let report = c.info.parent.is_some() && !c.info.archived && !c.info.watch;
        c.info.running = false;
        c.info.busy = false;
        c.gate.taken = None;
        let why = error.as_deref().unwrap_or("exited");
        let report = report.then(|| format!("sub-agent stopped: {why}"));
        push(d.port, c, Event::Stopped { error });
        let _ = d.changed.send(());
        report
    };
    if let Some(report) = report_to_parent {
        let _ = notify_parent(d, id, &report, false, false);
    }
}

/// Base64-encoded files must fit in one WebSocket frame.
const MAX_FILE_BYTES: usize = 10 << 20;

/// `roots`: folders the file must be in, or `None` for anywhere.
fn preview_file(path: &Path, roots: Option<Vec<PathBuf>>) -> Result<Upload, String> {
    let failed = |e| format!("cannot read file: {e}");
    let resolved = path.canonicalize().map_err(failed)?;
    if let Some(roots) = roots {
        let inside = |r: &PathBuf| r.canonicalize().is_ok_and(|r| resolved.starts_with(r));
        if !roots.iter().any(inside) {
            return Err("only files in project folders can be previewed \
                        (preview_any_file in ~/.faden/settings.json allows others)"
                .into());
        }
    }
    if !resolved.metadata().map_err(failed)?.is_file() {
        return Err("only regular files can be previewed".into());
    }
    // A file can be replaced between checking its type and opening it.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(resolved)
        .map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err("only regular files can be previewed".into());
    }
    let limit = MAX_FILE_BYTES as u64;
    if meta.len() > limit {
        return Err("files over 10 MiB cannot be previewed".into());
    }
    let mut bytes = vec![];
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err("files over 10 MiB cannot be previewed".into());
    }
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok(Upload {
        name,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

fn attachments(d: &Daemon, chat: &str) -> PathBuf {
    state_dir(d.port).join("attachments").join(chat)
}

/// Save a message's files under the state dir and list their paths after its text.
fn attach(d: &Daemon, chat: &str, text: String, files: Vec<Upload>) -> Result<String, String> {
    if files.is_empty() {
        return Ok(text);
    }
    // `chat` names a folder below: only an existing chat id may.
    if !d.chats.lock().unwrap().contains_key(chat) {
        return Err(format!("no chat {chat}"));
    }
    let mut bytes = vec![];
    for f in &files {
        let data = base64::engine::general_purpose::STANDARD
            .decode(&f.data)
            .map_err(|e| format!("{}: not base64: {e}", f.name))?;
        bytes.push(data);
    }
    if bytes.iter().map(Vec::len).sum::<usize>() > MAX_FILE_BYTES {
        return Err("files over 10 MB in one message".into());
    }
    let dir = attachments(d, chat);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot save files: {e}"))?;
    let mut text = if text.is_empty() {
        "Attached files:".to_string()
    } else {
        format!("{text}\n\nAttached files:")
    };
    for (f, data) in files.iter().zip(bytes) {
        // Only the last path part, so a name can't climb out of the folder.
        let name = Path::new(&f.name)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let path = dir.join(format!("{}-{name}", random_hex(4)));
        std::fs::write(&path, data).map_err(|e| format!("cannot save {name}: {e}"))?;
        text += &format!("\n- {}", path.display());
    }
    Ok(text)
}

/// Queue a turn, taking any pending sub-agent notes with it.
fn enqueue(d: &Daemon, chat: &str, turn: Turn) -> Result<(), String> {
    enqueue_shared(d, chat, turn, None)
}

/// `enqueue` for a human's message; `intro` is what the agent is told about who shares the
/// chat ("" = nobody), sent ahead of the message when it changed since last told.
fn enqueue_shared(
    d: &Daemon,
    chat: &str,
    mut turn: Turn,
    intro: Option<String>,
) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    // Ids come from clients: a resent one is a duplicate, and reusing another's would let a
    // member pose as their message. Dropped quietly, as a replay.
    // ponytail: scans the queue and the last 1000 events.
    let seen =
        c.log.iter().rev().take(1000).any(
            |e| matches!(e, Event::Queued { id, .. } | Event::User { id, .. } if *id == turn.id),
        );
    if seen || c.queue.turns.iter().any(|t| t.id == turn.id) {
        return Ok(());
    }
    // Kicked since its frame was checked? Under the chats lock, so `set_member` either sees
    // this turn to drop it or this sees the member gone.
    if let Some(by) = &turn.by
        && *by != *d.owner
        && !d
            .members
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.member.name == *by)
    {
        return Err("you were removed from this machine's shares".into());
    }
    if c.info.archived {
        return Err(format!(
            "chat {chat} is archived; it takes no more messages"
        ));
    }
    let queued = Event::Queued {
        id: turn.id.clone(),
        text: turn.text.clone(),
        from: turn.from.clone(),
        attention: turn.attention,
        by: turn.by.clone(),
    };
    turn.notes = c.queue.notes.clone();
    if c.info.watch {
        return Err(format!(
            "chat {chat} mirrors a session run elsewhere; it is read-only"
        ));
    }
    if !c.info.running || (c.gate.closed && c.info.switching.is_none()) {
        return Err(format!("chat {chat} is not running"));
    }
    if c.queue.turns.len() >= QUEUE {
        return Err(format!("queue full ({QUEUE} messages)"));
    }
    if let Some(intro) = intro
        && intro != c.queue.roster
    {
        turn.notes.push(match intro.is_empty() {
            true => {
                "[faden]: This chat is no longer shared; messages are the owner's again.".into()
            }
            false => intro.clone(),
        });
        c.queue.roster = intro;
    }
    c.queue.notes.clear();
    c.queue.turns.push(turn);
    save_queue(&queue_path(d.port, chat), &c.queue);
    // Under the chat lock, so it is logged before the runner can log the turn's User event.
    push(d.port, c, queued);
    c.wake.notify_one();
    Ok(())
}

/// A queued message the runner hasn't taken yet, for editing.
/// Only its author or the owner (`who` = `None`) may touch it.
fn waiting<'a>(
    c: &'a mut Chat,
    who: Option<&str>,
    chat: &str,
    id: &str,
) -> Result<&'a mut Turn, String> {
    if c.gate.taken.as_deref() == Some(id) {
        return Err("that message has started".into());
    }
    let turn = (c.queue.turns.iter_mut())
        .find(|t| t.id == id)
        .ok_or(format!("no queued message {id} in chat {chat}"))?;
    match members::may_touch(who, turn.by.as_deref()) {
        true => Ok(turn),
        false => Err("only its author or the owner can change that message".into()),
    }
}

fn hold(d: &Daemon, who: Option<&str>, chat: &str, id: &str) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    waiting(c, who, chat, id)?;
    *c.gate.held.entry(id.into()).or_default() += 1;
    Ok(())
}

fn edit(
    d: &Daemon,
    who: Option<&str>,
    chat: &str,
    id: &str,
    text: Option<String>,
) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    if let Some(text) = text {
        let turn = waiting(c, who, chat, id)?;
        turn.text = text.clone();
        let queued = Event::Queued {
            id: id.into(),
            text,
            from: turn.from.clone(),
            attention: turn.attention,
            by: turn.by.clone(),
        };
        save_queue(&queue_path(d.port, chat), &c.queue);
        push(d.port, c, queued);
    }
    // One holder lets go; others still editing keep it waiting.
    if let Some(n) = c.gate.held.get_mut(id) {
        *n -= 1;
        if *n == 0 {
            c.gate.held.remove(id);
        }
    }
    c.wake.notify_one();
    Ok(())
}

fn unqueue(d: &Daemon, who: Option<&str>, chat: &str, id: &str) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    waiting(c, who, chat, id)?;
    c.queue.turns.retain(|t| t.id != id);
    c.gate.held.remove(id);
    save_queue(&queue_path(d.port, chat), &c.queue);
    push(d.port, c, Event::Unqueued { id: id.into() });
    c.wake.notify_one();
    Ok(())
}

/// The `spawn` tool: a sub-agent of `parent` in a fresh worktree of `repo`, by default the
/// parent's. A `peer` is top-level instead: no parent, no reports, no merging on its own.
#[allow(clippy::too_many_arguments)]
pub fn spawn_subagent(
    d: &Daemon,
    parent: &str,
    name: &str,
    task: &str,
    harness: Option<Harness>,
    model: Option<String>,
    repo: Option<&str>,
    peer: bool,
) -> Result<String, String> {
    if task.trim().is_empty() {
        return Err("task is empty".into());
    }
    check_name(name)?;
    let (cwd, mode, harness) = {
        let chats = d.chats.lock().unwrap();
        let p = &chats.get(parent).ok_or(format!("no chat {parent}"))?.info;
        let harness = harness.unwrap_or(p.harness);
        // A peer has no parent for `start` to check: without this, Codex could leave its sandbox.
        if peer {
            let infos = chats.iter().map(|(k, c)| (k.as_str(), &c.info)).collect();
            check_spawn(&infos, parent, harness, &d.settings)?;
        }
        (p.cwd.clone(), p.permission_mode.clone(), harness)
    };
    let branch = name;
    let home = std::env::home_dir().ok_or("no home dir")?;
    let path = home.join(".faden/workspaces").join(name);
    worktree(d, &repo_dir(repo, cwd)?, &path, branch)?;
    let chat = create(
        d,
        harness,
        name.into(),
        None,
        model,
        mode,
        path.clone(),
        None,
        (!peer).then(|| parent.into()),
        false,
    )?;
    if let Some(ws) = chat.workspace.as_ref().filter(|_| !peer) {
        let mut tree = d.tree.lock().unwrap();
        if let Some(w) = tree
            .workspaces
            .iter_mut()
            .find(|w| w.id == *ws && w.path == path)
        {
            w.parent_chat = Some(parent.into());
        }
        save_tree(d.port, &tree);
    }
    if !peer {
        let started = Event::SubagentStarted {
            chat: chat.id.clone(),
            name: name.into(),
            task: task.into(),
        };
        record(d, parent, started);
    }
    let brief = brief(parent, peer, &path, branch, task);
    let turn = Turn {
        id: random_hex(8),
        text: brief,
        ..Default::default()
    };
    enqueue(d, &chat.id, turn)?;
    let (kind, then) = match peer {
        true => ("peer", "It does not report back; the human steers it."),
        false => ("sub-agent", "It reports back via notify_parent."),
    };
    Ok(format!(
        "Started {kind} {} in {} on branch {branch}. {then}",
        chat.id,
        path.display()
    ))
}

/// The first message of a spawned chat.
fn brief(parent: &str, peer: bool, path: &Path, branch: &str, task: &str) -> String {
    let path = path.display();
    let (who, then) = match peer {
        true => (
            "an independent agent",
            "When your work is ready, commit atomically, then wait for the human: do not merge \
             or push unless they ask.",
        ),
        false => (
            "a sub-agent",
            "When your work is ready, commit atomically, rebase on the default branch, \
             fast-forward it to your work and push (no PR); you own that merge. Report to your \
             parent with the `notify_parent` tool (faden MCP server): wake=true when done, \
             blocked or needing a decision; wake=false for progress.",
        ),
    };
    format!(
        "You are {who} started by Faden chat {parent}. You work in your own git worktree \
         ({path}) on branch {branch}. {then}\n\nTask:\n{task}"
    )
}

/// Where to take a sub-agent's worktree from. Git itself rejects a folder outside any repo.
fn repo_dir(repo: Option<&str>, parent: PathBuf) -> Result<PathBuf, String> {
    let Some(repo) = repo else { return Ok(parent) };
    let path = PathBuf::from(repo);
    if path.is_absolute() && path.is_dir() {
        Ok(path)
    } else {
        Err(format!("no such repo {repo} (use an absolute path)"))
    }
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

/// `git worktree add` of the repo containing `cwd`, at `path`, on a new `branch`.
fn worktree(d: &Daemon, cwd: &Path, path: &Path, branch: &str) -> Result<(), String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let p = path.to_str().ok_or("non-utf8 path")?;
    // A checkout showing a try is on a throwaway snapshot; branch from where it goes back to.
    let base = d
        .tree
        .lock()
        .unwrap()
        .workspaces
        .iter()
        .find(|w| w.path == top)
        .and_then(|w| w.trial.as_ref())
        .map_or("HEAD".to_string(), |t| t.back.clone());
    git(&top, &["worktree", "add", "-b", branch, p, &base])?;
    Ok(())
}

/// `~/x` → the daemon's home; browsers can't know it.
fn expand(p: &Path) -> PathBuf {
    match (p.strip_prefix("~"), std::env::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => p.to_path_buf(),
    }
}

/// The workspace for a chat in `cwd` (see `Tree::place`), saved if changed. The tree stays
/// locked across git, so two chats at once can't add the same repo twice.
// ponytail: git runs on the caller's async task; a few ms per new chat.
fn place(d: &Daemon, cwd: &Path, parent: Option<&str>) -> Option<String> {
    let parent_ws = parent.and_then(|p| {
        let chats = d.chats.lock().unwrap();
        chats.get(p).and_then(|c| c.info.workspace.clone())
    });
    let mut tree = d.tree.lock().unwrap();
    let before = tree.clone();
    let ws = tree.place(cwd, git_of(cwd), parent_ws.as_deref(), &mut || {
        random_hex(4)
    });
    if *tree != before {
        save_tree(d.port, &tree);
    }
    ws
}

/// Add the repo at `path` (any folder in it) as a one-repo project.
fn add_repo(d: &Daemon, path: &Path) -> Result<(), String> {
    let path = expand(path)
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let g = git_of(&path).ok_or(format!("{} is not a git repo", path.display()))?;
    git(&g.repo, &["rev-parse", "--verify", "HEAD"])
        .map_err(|_| format!("{} has no commit yet", g.repo.display()))?;
    let mut tree = d.tree.lock().unwrap();
    tree.add_repo(&g.repo, &mut || random_hex(4));
    save_tree(d.port, &tree);
    drop(tree);
    let _ = d.changed.send(());
    Ok(())
}

/// The icon of a project's first repo, read once per daemon run (`None` is cached too).
// ponytail: cached until restart, so an icon added meanwhile shows after the next start.
fn project_icon(project: &str, repos: &[PathBuf]) -> Option<crate::proto::ProjectIcon> {
    static CACHE: Mutex<Option<HashMap<String, Option<crate::proto::ProjectIcon>>>> =
        Mutex::new(None);
    if let Some(hit) = CACHE.lock().unwrap().get_or_insert_default().get(project) {
        return hit.clone();
    }
    let icon = repos
        .first()
        .and_then(|r| crate::tree::find_icon(r))
        .and_then(|(path, mime)| {
            Some(crate::proto::ProjectIcon {
                mime: mime.into(),
                data: base64::engine::general_purpose::STANDARD.encode(std::fs::read(path).ok()?),
            })
        });
    (CACHE.lock().unwrap().get_or_insert_default()).insert(project.into(), icon.clone());
    icon
}

/// A new branch `name` in a fresh worktree of `project`'s repo, then a chat in it.
fn new_workspace(
    d: &Daemon,
    project: &str,
    name: &str,
    harness: Harness,
) -> Result<ChatInfo, String> {
    // No name: a ship name for chat and branch alike, renamed after the first message.
    let title = match name.trim() {
        "" => Some(ship_name(&d.chats.lock().unwrap())),
        _ => None,
    };
    let mut name = title.as_deref().map(slug).unwrap_or(name.into());
    check_name(&name)?;
    let repo = {
        let tree = d.tree.lock().unwrap();
        match tree.projects.iter().find(|p| p.id == project) {
            None => return Err(format!("no project {project}")),
            Some(p) if p.disabled => return Err(format!("project {} is disabled", p.name)),
            _ => {}
        }
        // ponytail: one repo per workspace; multi-repo needs a folder of worktrees.
        match tree.repo_paths(project).as_slice() {
            [r] => r.clone(),
            _ => return Err("only one-repo projects get new workspaces for now".into()),
        }
    };
    // Flat, like spawned worktrees: one name, one folder.
    let home = std::env::home_dir().ok_or("no home dir")?;
    let taken = |n: &str| {
        home.join(".faden/workspaces").join(n).exists()
            || git(
                &repo,
                &["rev-parse", "--verify", "-q", &format!("refs/heads/{n}")],
            )
            .is_ok()
    };
    // A ship name used before (its folder outlives a rename) gets a suffix.
    if title.is_some() && taken(&name) {
        name = format!("{name}-{}", random_hex(2));
    }
    let name = &name;
    let path = home.join(".faden/workspaces").join(name);
    if path.exists() {
        return Err(format!("{} exists already", path.display()));
    }
    worktree(d, &repo, &path, name)?;
    let id = random_hex(4);
    {
        let mut tree = d.tree.lock().unwrap();
        tree.workspaces.push(Workspace {
            id: id.clone(),
            project: project.into(),
            name: name.into(),
            branch: Some(name.into()),
            path,
            parent_chat: None,
            trial: None,
            pr: None,
        });
        save_tree(d.port, &tree);
    }
    let mut chat = create(
        d,
        harness,
        title.clone().unwrap_or(name.into()),
        None,
        None,
        "auto".into(),
        PathBuf::new(),
        Some(id),
        None,
        false,
    )?;
    if title.is_some() {
        chat.auto_name = true;
        let mut chats = d.chats.lock().unwrap();
        if let Some(c) = chats.get_mut(&chat.id) {
            c.info.auto_name = true;
            save(d.port, &chats);
        }
    }
    Ok(chat)
}

/// `Try`: see `trial`. Saved and announced on success. `refresh_only`: a no-op unless `ws` is
/// what main shows.
// ponytail: git runs under the tree lock; a chat may start in main between the busy check and
// the checkout.
fn try_on_main(d: &Daemon, ws: &str, refresh_only: bool) -> Result<(), String> {
    let mut tree = d.tree.lock().unwrap();
    let w = tree
        .workspace(ws)
        .ok_or(format!("no workspace {ws}"))?
        .clone();
    let mi = tree
        .workspaces
        .iter()
        .position(|m| m.project == w.project && m.branch.is_none() && m.name == "main")
        .ok_or("project has no main workspace")?;
    let main = tree.workspaces[mi].clone();
    if refresh_only && main.trial.as_ref().is_none_or(|t| t.workspace != w.id) {
        return Ok(());
    }
    if d.chats
        .lock()
        .unwrap()
        .values()
        .any(|c| c.info.workspace.as_deref() == Some(&main.id) && c.info.running && c.info.busy)
    {
        return Err("a chat is working in main; wait until it is idle".into());
    }
    if w.branch.is_none() {
        let t = main
            .trial
            .as_ref()
            .ok_or("nothing is being tried on main")?;
        let note = trial::undo(&main.path, t)?;
        tree.workspaces[mi].trial = None;
        save_tree(d.port, &tree);
        drop(tree);
        let _ = d.changed.send(());
        return note.map_or(Ok(()), Err);
    }
    let t = trial::try_on(&main.path, &w.path, &w.id, &w.name, main.trial)?;
    tree.workspaces[mi].trial = Some(t);
    save_tree(d.port, &tree);
    drop(tree);
    let _ = d.changed.send(());
    Ok(())
}

/// Undo a try once its branch is merged into the branch main was on, however it got merged.
/// An undo that would lose main's edits is refused and reported once to the tried chats.
fn untry_merged(d: &Daemon) {
    let mut warned = HashSet::new();
    loop {
        let tried: Vec<_> = {
            let tree = d.tree.lock().unwrap();
            tree.workspaces
                .iter()
                .filter_map(|m| {
                    let t = m.trial.clone()?;
                    let branch = tree.workspace(&t.workspace)?.branch.clone()?;
                    Some((m.id.clone(), m.path.clone(), t, branch))
                })
                .collect()
        };
        for (main, path, t, branch) in tried {
            if !trial::merged(&path, &t, &branch) {
                continue;
            }
            match try_on_main(d, &main, false) {
                Ok(()) => {
                    warned.remove(&main);
                }
                Err(e) if warned.insert(main.clone()) => {
                    let message = format!("{branch} is merged; main still shows its try: {e}");
                    let chats: Vec<_> = (d.chats.lock().unwrap().values())
                        .filter(|c| c.info.workspace.as_deref() == Some(&t.workspace))
                        .map(|c| c.info.id.clone())
                        .collect();
                    for c in chats {
                        record(
                            d,
                            &c,
                            Event::Error {
                                message: message.clone(),
                            },
                        );
                    }
                    eprintln!("faden: {message}");
                }
                Err(_) => {}
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

/// `DeleteWorkspace`. Uncommitted work blocks it; unmerged commits don't (the UI asks first).
fn delete_workspace(d: &Daemon, ws: &str) -> Result<(), String> {
    sync_branch(d, ws); // renamed since the last turn: delete the branch it has now
    let (w, main) = {
        let tree = d.tree.lock().unwrap();
        let w = tree
            .workspace(ws)
            .ok_or(format!("no workspace {ws}"))?
            .clone();
        let main = tree
            .main_of(&w.project)
            .ok_or("project has no main workspace")?;
        if main.trial.as_ref().is_some_and(|t| t.workspace == w.id) {
            return Err(format!("{} is tried on main; undo that first", w.name));
        }
        (w, main.path.clone())
    };
    let branch = w.branch.as_deref().ok_or("main can't be deleted")?;
    let chats: Vec<String> = {
        let chats = d.chats.lock().unwrap();
        let mine: Vec<_> = chats
            .values()
            .filter(|c| c.info.workspace.as_deref() == Some(ws) && !c.info.archived)
            .collect();
        if mine
            .iter()
            .any(|c| c.info.busy || !c.queue.turns.is_empty())
        {
            return Err(format!(
                "a chat is working in {}; wait until it is idle",
                w.name
            ));
        }
        mine.iter().map(|c| c.info.id.clone()).collect()
    };
    // Checked before archiving, so a refusal leaves the chats running.
    if w.path.is_dir() && !git(&w.path, &["status", "--porcelain"])?.is_empty() {
        return Err(format!("{} has uncommitted changes", w.name));
    }
    for c in chats {
        archive(d, &c, true)?; // the user was warned; the worktree and branch go next
    }
    if w.path.is_dir() {
        let p = w.path.to_str().ok_or("non-utf8 path")?;
        // No --force: git still refuses if files changed since the check above.
        git(&main, &["worktree", "remove", p])?;
    }
    let r = format!("refs/heads/{branch}");
    if git(&main, &["rev-parse", "--verify", "-q", &r]).is_ok() {
        git(&main, &["branch", "-D", branch])?;
    }
    let mut tree = d.tree.lock().unwrap();
    tree.workspaces.retain(|x| x.id != ws);
    save_tree(d.port, &tree);
    drop(tree);
    let _ = d.changed.send(());
    Ok(())
}

/// Does `token` open `chat`'s MCP tools? Only that chat's own token does.
pub fn chat_token_ok(d: &Daemon, chat: &str, token: &str) -> bool {
    let chats = d.chats.lock().unwrap();
    chats.get(chat).is_some_and(|c| same(token, &c.token))
}

/// The `notify_parent` tool: `wake` starts a parent turn, else a note in the parent chat.
/// `attention` marks it as needing the human.
pub fn notify_parent(
    d: &Daemon,
    chat: &str,
    text: &str,
    wake: bool,
    attention: bool,
) -> Result<String, String> {
    let parent = {
        let chats = d.chats.lock().unwrap();
        let c = chats.get(chat).ok_or(format!("no chat {chat}"))?;
        c.info.parent.clone().ok_or("this chat has no parent")?
    };
    let note = Event::AgentNote {
        from: chat.into(),
        text: text.into(),
        attention,
    };
    if wake {
        // The turn's own events show the report; a note too would show it twice.
        let turn = Turn {
            id: random_hex(8),
            text: text.into(),
            from: Some(chat.into()),
            attention,
            ..Default::default()
        };
        // A parent that can't take a turn still shows it to the human.
        enqueue(d, &parent, turn).inspect_err(|_| record(d, &parent, note))?;
        Ok("parent woken".into())
    } else {
        record(d, &parent, note);
        let mut chats = d.chats.lock().unwrap();
        let c = chats.get_mut(&parent).ok_or("parent is gone")?;
        c.queue.notes.push(sub_agent_line(chat, text));
        save_queue(&queue_path(d.port, &parent), &c.queue);
        Ok("parent informed".into())
    }
}

/// The list rides along in every chat listing, so keep it a todo list.
const MAX_TODOS: usize = 100;

/// The `todos` tool: replace `chat`'s todo list, unless a human edited it since the agent last
/// saw it. Checked and written under one lock, so no board edit falls between.
pub fn set_todos(d: &Daemon, chat: &str, items: Value) -> Result<String, String> {
    let items: Vec<Todo> = serde_json::from_value(items).map_err(|e| format!("bad items: {e}"))?;
    if items.len() > MAX_TODOS {
        return Err("too many items (max 100): drop finished ones".into());
    }
    let n = items.len();
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    if c.queue.todos_unseen {
        c.queue.todos_unseen = false;
        save_queue(&queue_path(d.port, chat), &c.queue);
        return Err(stale_todos(&c.info.todos));
    }
    let live: Vec<&ChatInfo> = chats
        .values()
        .map(|c| &c.info)
        .filter(|i| i.parent.as_deref() == Some(chat) && i.running && !i.archived)
        .collect();
    let warn = crowded(&items, &live);
    write_todos(d, &mut chats, chat, items, None);
    Ok(format!("saved {n} items{warn}"))
}

/// A soft warning for tasks with more than one running sub-agent; never blocks the write.
fn crowded(items: &[Todo], live: &[&ChatInfo]) -> String {
    let named = |i: &ChatInfo, a: &str| {
        i.id == a || i.name == a || i.cwd.file_name().is_some_and(|f| f == a)
    };
    let mut out = String::new();
    for t in items {
        let on: Vec<&str> = t
            .agents
            .iter()
            .filter(|a| live.iter().any(|i| named(i, a)))
            .map(String::as_str)
            .collect();
        if on.len() > 1 {
            out += &format!(
                "\nnote: {:?} has {} running agents ({}); keep at most one running per task.",
                t.title,
                on.len(),
                on.join(", ")
            );
        }
    }
    out
}

/// The refusal of an agent write that would overwrite a human's edit.
fn stale_todos(current: &[Todo]) -> String {
    format!(
        "not saved: the human edited your todo list since you last saw it. It is now:\n{}\n\
        Merge your changes into it and call todos again.",
        serde_json::to_string(current).expect("serialize todos")
    )
}

/// A human's board edit: applied to the current list, logged, and noted for the agent.
fn edit_todo(d: &Daemon, chat: &str, op: &TodoOp) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    // Its agent would never get the note.
    if c.info.archived || c.info.watch || !c.info.running {
        return Err(format!(
            "chat {chat} is not running; its todos are read-only"
        ));
    }
    let mut items = c.info.todos.clone();
    let what = op.apply(&mut items)?;
    if items.len() > MAX_TODOS {
        return Err("too many items (max 100)".into());
    }
    // One note however many edits: Toggling a status five times shouldn't queue five lines.
    match c.queue.notes.iter_mut().find(|n| n.starts_with(TODO_NOTE)) {
        Some(n) => *n += &format!("; {what}"),
        None => c.queue.notes.push(format!("{TODO_NOTE}{what}")),
    }
    c.queue.todos_unseen = true;
    save_queue(&queue_path(d.port, chat), &c.queue);
    write_todos(d, &mut chats, chat, items, Some("human".into()));
    Ok(())
}

/// Log a new todo list and keep it in the chat's info; the caller holds the lock.
fn write_todos(
    d: &Daemon,
    chats: &mut HashMap<String, Chat>,
    chat: &str,
    items: Vec<Todo>,
    by: Option<String>,
) {
    let Some(c) = chats.get_mut(chat) else {
        return;
    };
    c.info.todos = items.clone();
    push(d.port, c, Event::Todos { items, by });
    save(d.port, chats);
    let _ = d.changed.send(());
}

/// Show an approval card in `chat` and wait for the human's answer. No answer means deny.
/// `Some(answers)` is an allow; answers are the picks for an AskUserQuestion, else null.
pub async fn request_approval(d: &Daemon, chat: &str, tool: String, input: Value) -> Option<Value> {
    let id = random_hex(8);
    let (tx, rx) = oneshot::channel();
    match d.chats.lock().unwrap().get_mut(chat) {
        Some(c) => c.approvals.insert(id.clone(), tx),
        None => return None,
    };
    // Also resolves the card if this future is dropped: the harness gave up on the call.
    let mut pending = Pending {
        d,
        chat,
        id: id.clone(),
        allow: false,
    };
    record(d, chat, Event::ApprovalRequested { id, tool, input });
    let mut answer = None;
    match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
        Ok(a) => answer = a.ok().flatten(),
        Err(_) => record(
            d,
            chat,
            Event::Error {
                message: "approval timed out after 10 minutes: denied".into(),
            },
        ),
    }
    pending.allow = answer.is_some();
    answer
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

/// Stop the chat's running turn: deny its open approvals, then tell the runner.
fn interrupt(d: &Daemon, chat: &str) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    // Denied first, so a Codex approval resolves before the runner's interrupt branch fires.
    c.approvals.drain().for_each(|(_, tx)| drop(tx.send(None)));
    // Waiters only: a click while idle must not stop the next turn.
    c.gate.interrupt.notify_waiters();
    Ok(())
}

/// Answer one pending approval; each id can be answered once.
fn approve(d: &Daemon, chat: &str, id: &str, answer: Option<Value>) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    let tx = c.approvals.remove(id);
    tx.and_then(|tx| tx.send(answer).ok())
        .ok_or(format!("no pending approval {id} (already answered?)"))
}

/// May `parent` get another sub-agent? Pure, so the limits are easy to test.
fn check_spawn(
    chats: &HashMap<&str, &ChatInfo>,
    parent: &str,
    harness: Harness,
    s: &Settings,
) -> Result<(), String> {
    let mut depth = 1; // the new chat's level below its top-level ancestor
    let mut cur = chats.get(parent).ok_or(format!("no chat {parent}"))?;
    // Keep Codex spawn requests on the Codex harness.
    if matches!(cur.harness, Harness::Codex) && matches!(harness, Harness::Claude) {
        return Err("a Codex chat can only start Codex sub-agents".into());
    }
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
    if let Event::Usage(new) = event {
        let mut all = d.usage.lock().unwrap();
        match all.iter_mut().find(|u| u.harness == new.harness) {
            Some(u) => {
                u.five_hour = new.five_hour.or(u.five_hour);
                u.weekly = new.weekly.or(u.weekly);
            }
            None => all.push(new),
        }
        let _ = d.changed.send(());
        return;
    }
    let mut chats = d.chats.lock().unwrap();
    // Gone after `remove`: its runner may still report the harness exiting.
    let Some(c) = chats.get_mut(chat) else {
        return;
    };
    let mut save_list = false;
    if let Event::User { text, .. } = &event
        && c.info.auto_name
        && c.name_request.is_none()
    {
        c.info.auto_name = false;
        save_list = true;
        let prompt = format!(
            "Give the best two-word title for the task in this message to a coding agent. \
             Reply with the two words only.\n\n{}",
            text.chars().take(2000).collect::<String>()
        );
        start_naming(d, c, prompt, None);
    }
    if let Event::ToolFinished { id, output, .. } = &event
        && let Some(ws) = c.info.workspace.clone()
        && c.log.iter().any(
            |e| matches!(e, Event::ToolStarted { id: i, name, .. } if i == id && name == "Bash"),
        )
    {
        note_pr(d, &ws, output);
    }
    match &event {
        // Turn start/end changes the list, so sidebars can show which chats are working.
        // A Conductor mirror's state comes from Conductor instead (see `discover`): its
        // transcripts don't mark a turn's end.
        Event::User { .. } | Event::TurnCompleted { .. } if !c.info.conductor => {
            c.info.busy = matches!(event, Event::User { .. });
            // The turn started: the message now lives in the log, not the queue.
            // ponytail: a crash between the two writes sends it twice, rather than never.
            if matches!(event, Event::User { .. }) {
                c.gate.taken = None;
                if c.info.status == Some(ChatStatus::Backlog) {
                    c.info.status = Some(ChatStatus::InProgress);
                    save_list = true;
                }
            }
            if let Event::User { id, .. } = &event
                && let Some(i) = c.queue.turns.iter().position(|t| t.id == *id)
            {
                c.queue.turns.remove(i);
                save_queue(&queue_path(d.port, chat), &c.queue);
            }
            if matches!(event, Event::TurnCompleted { .. }) {
                refresh_diff(d, chat);
            }
            // A turn ended: pick up a renamed branch; main shows the tried worktree's new state.
            if let (Event::TurnCompleted { .. }, Some(ws)) = (&event, c.info.workspace.clone()) {
                let d = d.clone();
                tokio::task::spawn_blocking(move || {
                    sync_branch(&d, &ws);
                    if let Err(e) = try_on_main(&d, &ws, true) {
                        eprintln!("faden: refreshing the try on main: {e}");
                    }
                });
            }
            let _ = d.changed.send(());
        }
        // `approvals` changed just before these were recorded.
        Event::ApprovalRequested { .. } | Event::ApprovalResolved { .. } => {
            c.info.waiting = !c.approvals.is_empty();
            let _ = d.changed.send(());
        }
        // A turn the harness starts itself (e.g. a background task finished) has no User event.
        Event::Text { .. } | Event::ToolStarted { .. } | Event::ToolFinished { .. }
            if !c.info.busy && !c.info.conductor =>
        {
            c.info.busy = true;
            let _ = d.changed.send(());
        }
        Event::SessionStarted { session_id } => {
            if c.info.session.as_ref() != Some(session_id)
                || c.info.switching == Some(c.info.harness)
            {
                c.info.session = Some(session_id.clone());
                c.info.fork_from = None;
                if c.info.switching == Some(c.info.harness) {
                    c.info.switching = None;
                }
                save_list = true;
            }
        }
        Event::Commands { commands } if c.info.commands != *commands => {
            c.info.commands = commands.clone();
            save_list = true;
        }
        _ => {}
    }
    push(d.port, c, event);
    if save_list {
        save(d.port, &chats);
        let _ = d.changed.send(());
    }
}

/// Log to disk, then memory, then subscribers.
fn push(port: u16, c: &mut Chat, event: Event) {
    append(&events_path(port, &c.info.id), &event);
    c.log.push(event.clone());
    let _ = c.live.send((c.log.len() as u64, event)); // Err = nobody subscribed
}

/// Is a turn open: a `User` with no later `TurnCompleted` or `Stopped`?
fn busy(log: &[Event]) -> bool {
    log.iter()
        .rev()
        .find_map(|e| match e {
            Event::User { .. } => Some(true),
            Event::TurnCompleted { .. } | Event::Stopped { .. } | Event::HarnessChanged { .. } => {
                Some(false)
            }
            _ => None,
        })
        .unwrap_or(false)
}

/// Ids of approval requests the log has no answer for.
fn unresolved(log: &[Event]) -> Vec<String> {
    let mut open = vec![];
    for event in log {
        match event {
            Event::ApprovalRequested { id, .. } => open.push(id.clone()),
            Event::ApprovalResolved { id, .. } => open.retain(|o| o != id),
            _ => {}
        }
    }
    open
}

/// All of one daemon's state; per port, so a test daemon never touches the real one.
pub fn state_dir(port: u16) -> PathBuf {
    let home = std::env::home_dir().expect("home dir");
    home.join(format!(".faden/{port}"))
}

/// The worktree folder faden made for `cwd`, if `cwd` is one and no live chat besides `except` works in it.
fn retirable(chats: &HashMap<String, Chat>, cwd: &Path, except: &str) -> bool {
    let under = std::env::home_dir().is_some_and(|h| cwd.starts_with(h.join(".faden/workspaces")));
    under
        && cwd.is_dir()
        && !chats
            .values()
            .any(|o| !o.info.archived && o.info.id != except && o.info.cwd == cwd)
}

/// (uncommitted files, commits not merged into the main checkout's branch) in a worktree.
fn left_behind(cwd: &Path) -> (usize, usize) {
    let out = |args: &[&str]| git(cwd, args).unwrap_or_default();
    let dirty = out(&["status", "--porcelain"]).lines().count();
    let common = out(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let main = git(Path::new(&common), &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
    let unmerged = if main.is_empty() {
        0 // detached main: `branch -d` still protects the branch
    } else {
        out(&["rev-list", "--count", &format!("{main}..HEAD")])
            .parse()
            .unwrap_or(0)
    };
    (dirty, unmerged)
}

/// "3 uncommitted files, 2 unmerged commits", or None when nothing would be lost.
fn left_text(cwd: &Path) -> Option<String> {
    let (dirty, unmerged) = left_behind(cwd);
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let parts: Vec<_> = [
        (dirty > 0).then(|| format!("{dirty} uncommitted file{}", s(dirty))),
        (unmerged > 0).then(|| format!("{unmerged} unmerged commit{}", s(unmerged))),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Remove a clean worktree and its branch; git refuses an unmerged branch.
fn remove_worktree(cwd: &Path) {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    let branch = git(&["branch", "--show-current"]);
    let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    // `worktree remove` refuses a dirty worktree; `branch -d` refuses an unmerged branch.
    if git(&["status", "--porcelain"]).is_empty() {
        let main = PathBuf::from(common);
        let _ = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&main)
            .args(["worktree", "remove"])
            .arg(cwd)
            .output();
        let _ = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&main)
            .args(["branch", "-d", &branch])
            .output();
    }
}

/// Archived chats' worktrees that are now clean and merged go; anything else stays.
fn sweep_archived(d: &Daemon) {
    let cwds: HashSet<PathBuf> = {
        let chats = d.chats.lock().unwrap();
        chats
            .values()
            .filter(|c| c.info.archived && retirable(&chats, &c.info.cwd, &c.info.id))
            .map(|c| c.info.cwd.clone())
            .collect()
    };
    let mut any = false;
    for cwd in cwds {
        if left_behind(&cwd) == (0, 0) {
            remove_worktree(&cwd);
            any = true;
        }
    }
    if any {
        forget_gone_workspaces(d);
    }
}

/// Retire an idle chat: it stays listed with its log. Closing the gate ends the runner,
/// which kills the harness. A worktree under `~/.faden/workspaces` goes with its last chat if
/// it is clean, and its branch if merged. Unless `force`, uncommitted or unmerged work refuses
/// the archive; `sweep_archived` removes the rest later, once it is clean and merged.
fn archive(d: &Daemon, chat: &str, force: bool) -> Result<(), String> {
    if !force {
        let cwd = {
            let chats = d.chats.lock().unwrap();
            let c = chats.get(chat).ok_or(format!("no chat {chat}"))?;
            retirable(&chats, &c.info.cwd, chat).then(|| c.info.cwd.clone())
        };
        if let Some(left) = cwd.and_then(|c| left_text(&c)) {
            // The web UI matches this format to offer a forced archive.
            return Err(format!("archive {chat}: leaves {left}"));
        }
    }
    let cwd = {
        let mut chats = d.chats.lock().unwrap();
        let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
        if c.info.busy
            || !c.queue.turns.is_empty()
            || (c.info.running && c.info.switching.is_some())
        {
            return Err(format!("chat {chat} is working; wait until it is idle"));
        }
        c.info.archived = true;
        c.info.handoff = false;
        c.gate.closed = true;
        c.wake.notify_one();
        let cwd = c.info.cwd.clone();
        save(d.port, &chats);
        // A folder another chat still works in is kept.
        if !retirable(&chats, &cwd, chat) {
            drop(chats);
            let _ = d.changed.send(());
            return Ok(());
        }
        cwd
    };
    let _ = d.changed.send(());
    remove_worktree(&cwd);
    forget_gone_workspaces(d);
    Ok(())
}

fn forget_gone_workspaces(d: &Daemon) {
    let mut tree = d.tree.lock().unwrap();
    let before = tree.clone();
    let mut infos: Vec<ChatInfo> = d
        .chats
        .lock()
        .unwrap()
        .values()
        .map(|c| c.info.clone())
        .collect();
    tree.prune(&mut infos, |p| p.is_dir());
    if *tree != before {
        save_tree(d.port, &tree); // before chats.json: no saved chat names a missing record
        let mut chats = d.chats.lock().unwrap();
        for i in infos {
            if let Some(c) = chats.get_mut(&i.id) {
                c.info.workspace = i.workspace;
            }
        }
        save(d.port, &chats);
        let _ = d.changed.send(());
    }
}

/// Make a sub-agent top-level; `notify_parent` and the sub-agent limits read `parent` live.
fn detach_chat(d: &Daemon, chat: &str) -> Result<(), String> {
    let (parent, ws) = {
        let mut chats = d.chats.lock().unwrap();
        let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
        // `discover` would put a mirror's parent right back.
        if c.info.watch {
            return Err(format!("chat {chat} mirrors a session run elsewhere"));
        }
        let parent = c.info.parent.take();
        let parent = parent.ok_or(format!("chat {chat} has no parent"))?;
        let ws = c.info.workspace.clone();
        save(d.port, &chats);
        (parent, ws)
    };
    let mut tree = d.tree.lock().unwrap();
    if let Some(w) = tree
        .workspaces
        .iter_mut()
        .find(|w| Some(&w.id) == ws.as_ref() && w.parent_chat.as_ref() == Some(&parent))
    {
        w.parent_chat = None;
        save_tree(d.port, &tree);
    }
    drop(tree);
    let _ = d.changed.send(());
    Ok(())
}

/// End the terminal `claude` of a mirrored session and wait until its mirror stops, so the chat
/// can be taken over. A closed terminal is fine; Conductor sessions are refused.
async fn end_terminal(d: &Daemon, chat: &str) -> Result<(), String> {
    let info = d.chats.lock().unwrap().get(chat).map(|c| c.info.clone());
    let info = info.ok_or(format!("no chat {chat}"))?;
    if !info.watch || !info.running {
        return Ok(());
    }
    if info.conductor {
        return Err(format!(
            "chat {chat} is still open in Conductor; close it there first"
        ));
    }
    let session = info.session.unwrap_or_default();
    let harness = info.harness;
    let pid = tokio::task::spawn_blocking(move || {
        match harness {
            Harness::Claude => claude::terminals(),
            Harness::Codex => codex::terminals(),
        }
        .into_iter()
        .find(|t| t.session == session)
        .map(|t| t.pid)
    })
    .await
    .ok()
    .flatten();
    if let Some(pid) = pid {
        // SIGTERM: the CLI saves its transcript and exits; the terminal itself stays open.
        let ok = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Err(format!("cannot end the terminal session (pid {pid})"));
        }
    }
    // `discover` sees the process gone within a scan and stops the mirror.
    for _ in 0..50 {
        if !d
            .chats
            .lock()
            .unwrap()
            .get(chat)
            .is_some_and(|c| c.info.running)
        {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    Err(format!(
        "chat {chat}: its terminal did not close within 10s"
    ))
}

fn chat_info(d: &Daemon, chat: &str) -> Result<ChatInfo, String> {
    d.chats
        .lock()
        .unwrap()
        .get(chat)
        .map(|c| c.info.clone())
        .ok_or_else(|| format!("no chat {chat}"))
}

fn fork_conductor(d: &Daemon, chat: &str) -> Result<ChatInfo, String> {
    let mut info = chat_info(d, chat)?;
    if !info.watch || !info.conductor || !info.running || info.archived {
        return Err(format!("chat {chat} is not open in Conductor"));
    }
    if !info.cwd.is_dir() {
        return Err(format!("folder {} is gone", info.cwd.display()));
    }
    let session = info.session.take().ok_or("no Conductor session id")?;
    // Fail before creating a new chat if the harness history isn't available locally.
    match info.harness {
        Harness::Claude => claude::transcript(&session),
        Harness::Codex => codex::rollout(&session),
    }
    .map_err(|e| format!("cannot fork chat {chat}: {e:#}"))?;
    info.id = random_hex(4);
    info.name = format!("{} (fork)", info.name);
    info.fork_from = Some(session);
    info.parent = None;
    info.watch = false;
    info.conductor = false;
    info.handoff = false;
    info.busy = false;
    info.waiting = false;
    info.auto_name = false;
    info.todos.clear();
    info.commands.clear();
    start(d, info, Start::New)
}

fn conductor_handoff(d: &Daemon, chat: &str, cancel: bool) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let info = &mut chats.get_mut(chat).ok_or(format!("no chat {chat}"))?.info;
    if !info.watch || !info.conductor || info.archived || info.session.is_none() {
        return Err(format!("chat {chat} is not a Conductor mirror"));
    }
    info.handoff = !cancel;
    save(d.port, &chats);
    let _ = d.changed.send(());
    Ok(())
}

/// Keep the same log and subscriptions after the mirror's runner stops.
fn take_over(d: &Daemon, chat: &str, handoff: bool) -> Result<(), String> {
    start(d, chat_info(d, chat)?, Start::TakeOver { handoff })?;
    Ok(())
}

/// Does a chat in this state take a start request? Archived or stopped; never a running chat
/// or a read-only mirror (discovery follows those).
fn wants_start(info: &ChatInfo) -> bool {
    info.archived || (!info.running && !info.watch)
}

/// Bring back the folder of a sub-agent worktree that archiving or another session removed.
fn revive_folder(d: &Daemon, info: &mut ChatInfo) -> Result<(), String> {
    if !info.cwd.is_dir() {
        revive_worktree(d, info)?;
        // Placed while the folder was gone, it sat in the repo's main workspace.
        info.workspace = place(d, &info.cwd, info.parent.as_deref());
    }
    Ok(())
}

// ponytail: the wire message stays `unarchive` (no rename, no alias); it now means "start".
fn unarchive(d: &Daemon, chat: &str) -> Result<(), String> {
    let mut info = chat_info(d, chat)?;
    if !wants_start(&info) {
        return Ok(());
    }
    revive_folder(d, &mut info)?;
    info.archived = false;
    info.running = true;
    start(d, info, Start::Restore)?;
    save(d.port, &d.chats.lock().unwrap());
    Ok(())
}

/// Recreate a sub-agent worktree under ~/.faden/workspaces that archiving removed: from the
/// chat's project repo (else its parent's), on its old branch if it still exists, else a new one.
fn revive_worktree(d: &Daemon, info: &ChatInfo) -> Result<(), String> {
    let home = std::env::home_dir().ok_or("no home dir")?;
    let gone = || format!("folder {} is gone", info.cwd.display());
    if !info.cwd.starts_with(home.join(".faden/workspaces")) {
        return Err(gone());
    }
    let name = info
        .cwd
        .file_name()
        .ok_or_else(gone)?
        .to_string_lossy()
        .into_owned();
    let repo = {
        let t = d.tree.lock().unwrap();
        info.workspace
            .as_deref()
            .and_then(|w| t.workspace(w))
            .and_then(|w| t.repo_paths(&w.project).into_iter().next())
    };
    let repo = repo
        .or_else(|| {
            let chats = d.chats.lock().unwrap();
            Some(chats.get(info.parent.as_deref()?)?.info.cwd.clone())
        })
        .filter(|r| r.is_dir())
        .ok_or_else(gone)?;
    let p = info.cwd.to_str().ok_or("non-utf8 path")?;
    let _ = git(&repo, &["worktree", "prune"]);
    for branch in [format!("faden/{name}"), name.clone()] {
        if git(
            &repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .is_ok()
        {
            return git(&repo, &["worktree", "add", p, &branch]).map(|_| ());
        }
    }
    worktree(d, &repo, &info.cwd, &format!("faden/{name}"))
}

fn events_path(port: u16, chat: &str) -> PathBuf {
    state_dir(port).join(format!("events/{chat}.jsonl"))
}

fn queue_path(port: u16, chat: &str) -> PathBuf {
    state_dir(port).join(format!("queue/{chat}.json"))
}

/// One event per line, so line n is seq n.
fn append(path: &Path, event: &Event) {
    let line = serde_json::to_string(event).expect("serialize event") + "\n";
    let res = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = res {
        eprintln!("faden: cannot write {}: {e}", path.display());
    }
}

/// The saved log, if there is one. A partial last line (crash mid-write) is cut off the file.
fn load_log(path: &Path) -> Option<Vec<Event>> {
    let mut bytes = std::fs::read(path).ok()?;
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    if end < bytes.len() {
        bytes.truncate(end);
        let cut = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| f.set_len(end as u64));
        if let Err(e) = cut {
            eprintln!("faden: cannot truncate {}: {e}", path.display());
        }
    }
    let events = bytes.split_inclusive(|&b| b == b'\n').map(|line| {
        // A bad line keeps its place, so later seqs don't shift.
        serde_json::from_slice(line).unwrap_or_else(|e| Event::Error {
            message: format!("unreadable log line: {e}"),
        })
    });
    Some(events.collect())
}

fn load_queue(path: &Path) -> Queue {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Queue::default(); // nothing was ever queued
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        eprintln!("faden: bad {}: {e}", path.display());
        Queue::default()
    })
}

fn save_queue(path: &Path, queue: &Queue) {
    write_atomic(
        path,
        &serde_json::to_string(queue).expect("serialize queue"),
    );
}

/// Write then rename, so a crash mid-write never leaves a truncated file.
fn write_atomic(path: &Path, text: &str) {
    if let Err(e) = replace_file(path, text) {
        eprintln!("faden: {e:#}");
    }
}

fn replace_file(path: &Path, text: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)
        .and_then(|_| std::fs::rename(tmp, path))
        .with_context(|| format!("cannot save {}", path.display()))
}

/// Write the chat list, so the next daemon can bring every chat back.
fn save(port: u16, chats: &HashMap<String, Chat>) {
    if let Err(e) = persist_chats(port, chats) {
        eprintln!("faden: {e:#}");
    }
}

fn persist_chats(port: u16, chats: &HashMap<String, Chat>) -> anyhow::Result<()> {
    let infos: Vec<&ChatInfo> = chats.values().map(|c| &c.info).collect();
    let json = serde_json::to_string_pretty(&infos).expect("serialize chats");
    replace_file(&state_dir(port).join("chats.json"), &json)
}

/// A saved chat as the new daemon starts it: nothing running from before the restart.
fn revive(mut info: ChatInfo) -> ChatInfo {
    info.busy = false; // a turn cut off by the restart is not running anymore
    info.waiting = false; // its approvals died with the old daemon
    info.running = !info.archived;
    info
}

/// Resume every saved chat under its old id: its session if it has one, else a fresh harness.
fn restore(d: &Daemon) -> anyhow::Result<()> {
    let dir = state_dir(d.port);
    // The list used to live next to the state dir; read it there until the new one exists.
    let old = dir.with_file_name(format!("chats-{}.json", d.port));
    let text = match std::fs::read_to_string(dir.join("chats.json"))
        .or_else(|_| std::fs::read_to_string(old))
    {
        Ok(t) => t,
        Err(_) => return Ok(()), // first start
    };
    let mut infos: Vec<ChatInfo> = serde_json::from_str(&text).context("bad saved chat list")?;
    // Chats from before workspaces, or whose workspace record is lost, get one now.
    {
        let mut tree = d.tree.lock().unwrap();
        let before = tree.clone();
        tree.prune(&mut infos, |p| p.is_dir());
        tree.migrate(&mut infos, git_of, &mut || random_hex(4));
        if *tree != before {
            save_tree(d.port, &tree); // before chats.json: no saved chat names a missing record
        }
    }
    // Every saved chat comes back, even one that never got a message: dropping it would lose
    // it from the sidebar. A harness that can't start leaves it listed as stopped.
    for mut info in infos {
        let id = info.id.clone();
        // A sub-agent worktree deleted while the daemon was down: recreate it (revive_worktree
        // refuses folders outside ~/.faden/workspaces, which stay stopped as before).
        if !info.archived
            && !info.watch
            && let Err(e) = revive_folder(d, &mut info)
        {
            eprintln!("faden: chat {id} folder not revived: {e}");
        }
        if let Err(e) = start(d, revive(info), Start::Restore) {
            eprintln!("faden: chat {id} not restored: {e}");
        }
    }
    save(d.port, &d.chats.lock().unwrap());
    Ok(())
}

/// Mirror every Claude Code or Codex session open in a terminal here, read-only, while it stays open.
async fn discover(d: Daemon) {
    let mut tick = 0u32;
    loop {
        tick = tick.wrapping_add(1);
        if tick % 30 == 1 {
            // About a minute apart: it runs git per archived worktree.
            let d = d.clone();
            let _ = tokio::task::spawn_blocking(move || sweep_archived(&d)).await;
        }
        let pending: Vec<_> = d
            .chats
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.info.handoff && !c.info.running && !c.info.archived)
            .filter_map(|c| Some((c.info.id.clone(), c.info.session.clone()?)))
            .collect();
        let sessions: Vec<_> = pending.iter().map(|(_, session)| session.clone()).collect();
        let (open, closed) = tokio::task::spawn_blocking(move || {
            let mut open = claude::terminals();
            open.extend(codex::terminals());
            open.extend(crate::conductor::sessions());
            let closed = crate::conductor::closed_sessions(&sessions).unwrap_or_else(|e| {
                eprintln!("faden: {e:#}");
                Default::default()
            });
            (open, closed)
        })
        .await
        .unwrap_or_default();
        for (chat, session) in pending {
            if closed.contains(&session)
                && !open.iter().any(|t| t.session == session)
                && let Err(message) = take_over(&d, &chat, true)
            {
                let _ = conductor_handoff(&d, &chat, true);
                record(&d, &chat, Event::Error { message });
            }
        }
        for t in &open {
            let known = {
                let chats = d.chats.lock().unwrap();
                chats
                    .values()
                    .find(|c| c.info.session.as_ref() == Some(&t.session))
                    .map(|c| c.info.clone())
            };
            let res = match known {
                // Not a mirror (faden runs it), archived by a human, or already followed.
                Some(info) if !info.watch || info.archived || info.running => Ok(()),
                // Its terminal resumed it: follow again.
                Some(info) => start(
                    &d,
                    info,
                    Start::Follow {
                        conductor: t.conductor,
                    },
                )
                .map(|_| ()),
                // A disabled project's sessions are not mirrored (existing chats carry on).
                None if git_of(&t.cwd)
                    .is_some_and(|g| d.tree.lock().unwrap().is_disabled(&g.repo)) =>
                {
                    Ok(())
                }
                None => create(
                    &d,
                    t.harness,
                    t.name.clone(),
                    Some(t.session.clone()),
                    None,
                    "auto".into(),
                    t.cwd.clone(),
                    None,
                    None,
                    true,
                )
                .map(|info| {
                    let mut chats = d.chats.lock().unwrap();
                    if let Some(c) = chats.get_mut(&info.id) {
                        c.info.conductor = t.conductor;
                    }
                    save(d.port, &chats);
                    let _ = d.changed.send(());
                }),
            };
            if let Err(e) = res {
                eprintln!("faden: cannot mirror session {}: {e}", t.session);
            }
        }
        // Conductor's mirrors take state, parent and work status from Conductor.
        {
            let mut chats = d.chats.lock().unwrap();
            let ids: HashMap<String, String> = chats
                .values()
                .filter_map(|c| Some((c.info.session.clone()?, c.info.id.clone())))
                .collect();
            let mut dirty = false;
            for t in open.iter().filter(|t| t.conductor) {
                let Some(c) = ids.get(&t.session).and_then(|id| chats.get_mut(id)) else {
                    continue;
                };
                if !c.info.watch {
                    continue; // taken over by faden
                }
                let parent = t.parent.as_ref().and_then(|p| ids.get(p)).cloned();
                let state = (parent, t.busy, t.waiting);
                if (c.info.parent.clone(), c.info.busy, c.info.waiting) != state {
                    dirty |= c.info.parent != state.0;
                    (c.info.parent, c.info.busy, c.info.waiting) = state;
                    let _ = d.changed.send(());
                }
                if t.status.is_some() && c.info.status != t.status {
                    dirty = true;
                    c.info.status = t.status;
                    let _ = d.changed.send(());
                }
            }
            if dirty {
                save(d.port, &chats);
            }
        }
        // Its terminal closed, or Conductor closed or archived it: stop following; it stays readable.
        for c in d.chats.lock().unwrap().values_mut() {
            if c.info.watch
                && c.info.running
                && !open
                    .iter()
                    .any(|t| c.info.session.as_ref() == Some(&t.session))
            {
                c.gate.closed = true;
                c.wake.notify_one();
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

fn review_directory<'a>(chat: &'a ChatInfo, tree: &'a Tree) -> Option<&'a Path> {
    if chat.archived || chat.effective_status() != Some(ChatStatus::InReview) {
        return None;
    }
    Some(
        match chat.workspace.as_deref().and_then(|id| tree.workspace(id)) {
            Some(w) => &w.path,
            None => &chat.cwd,
        },
    )
}

async fn refresh_pull_requests(d: Daemon) {
    loop {
        // Each folder with the PR its workspace remembered, if any.
        let paths: HashMap<PathBuf, Option<String>> = {
            let tree = d.tree.lock().unwrap();
            d.chats
                .lock()
                .unwrap()
                .values()
                .filter_map(|c| {
                    let dir = review_directory(&c.info, &tree)?;
                    let pr = c
                        .info
                        .workspace
                        .as_deref()
                        .and_then(|id| tree.workspace(id)?.pr.clone());
                    Some((dir.to_path_buf(), pr))
                })
                .collect()
        };
        let due: Vec<_> = {
            let mut cache = d.pull_requests.lock().unwrap();
            cache.retain(|dir, _| paths.contains_key(dir));
            paths
                .into_iter()
                .filter(|(dir, _)| {
                    cache
                        .get(dir)
                        .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(30))
                })
                .collect()
        };
        let lookups = stream::iter(due)
            .map(|(dir, pr)| async move {
                let mut result = github::pull_request(&dir, None).await;
                if let (PullRequestLookup::Missing, Some(url)) = (&result, &pr) {
                    result = github::pull_request(&dir, Some(url)).await;
                }
                (dir, result)
            })
            .buffer_unordered(4);
        let mut lookups = std::pin::pin!(lookups);
        while let Some((dir, result)) = lookups.next().await {
            let mut cache = d.pull_requests.lock().unwrap();
            let changed = cache
                .get(&dir)
                .is_none_or(|(_, previous)| *previous != result);
            cache.insert(dir, (Instant::now(), result));
            if changed {
                let _ = d.changed.send(());
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// The chat list, cut to what `who` may see.
fn list(d: &Daemon, who: &Who) -> ServerMsg {
    let mut chats: Vec<_> = d
        .chats
        .lock()
        .unwrap()
        .values()
        .map(|c| c.info.clone())
        .collect();
    let mut tree = d.tree.lock().unwrap().clone();
    let mut usage = d.usage.lock().unwrap().clone();
    let mut members = vec![];
    match &who.share {
        Some(share) => {
            let placed = members::placement(&chats);
            chats.retain(|c| members::can_see(&share.scope, &tree, &placed, &c.id));
            tree = members::cut_tree(&tree, &share.scope, &chats);
            usage.clear(); // the owner's accounts
        }
        None => {
            members = d
                .members
                .lock()
                .unwrap()
                .iter()
                .map(|m| m.member.clone())
                .collect()
        }
    }
    // Online: everyone for the owner; for a member, the owner and members on the same share.
    let mut online: Vec<Present> = (d.present.lock().unwrap().values())
        .filter(|p| match (&who.share, &p.share) {
            (Some(me), Some(them)) => me.scope == them.scope,
            _ => true,
        })
        .map(|p| Present {
            name: p.name.clone(),
            role: p.share.as_ref().map(|m| m.role),
        })
        .collect();
    online.sort_by(|a, b| a.name.cmp(&b.name));
    online.dedup();
    // Never stored; `github_of` caches it until the daemon restarts.
    for r in &mut tree.repos {
        r.github = github_of(&r.path);
    }
    let diffs = chats
        .iter()
        .filter_map(|c| Some((c.id.clone(), crate::diff::stat_of(&c.id)?)))
        .collect();
    let cache = d.pull_requests.lock().unwrap();
    let pull_requests = chats
        .iter()
        .filter_map(|c| {
            let (_, result) = cache.get(review_directory(c, &tree)?)?;
            Some((c.id.clone(), result.clone()))
        })
        .collect();
    ServerMsg::Chats {
        chats,
        tree,
        usage,
        protocol: crate::proto::PROTOCOL_VERSION,
        harness_switches: HARNESS_SWITCHES.to_vec(),
        version: Some(crate::version::current()),
        pull_requests,
        diffs,
        me: who.share.clone(),
        owner: d.owner.to_string(),
        members,
        online,
    }
}

/// Where to diff `chat`, and whether to count its whole branch: its folder if that is a git
/// repo (a mirror's too), and a worktree workspace's branch. `None` = no chat or not git.
fn diff_target(d: &Daemon, chat: &str) -> Option<(PathBuf, bool)> {
    let (cwd, ws) = {
        let chats = d.chats.lock().unwrap();
        let info = &chats.get(chat)?.info;
        (info.cwd.clone(), info.workspace.clone())
    };
    let branched = ws.is_some_and(|ws| {
        let tree = d.tree.lock().unwrap();
        tree.workspace(&ws).is_some_and(|w| w.branch.is_some())
    });
    git_of(&cwd).map(|_| (cwd, branched))
}

/// Recompute `chat`'s line counts off-thread and tell the sidebars if they moved.
fn refresh_diff(d: &Daemon, chat: &str) {
    let d = d.clone();
    let chat = chat.to_string();
    tokio::task::spawn_blocking(move || {
        let Some((dir, branched)) = diff_target(&d, &chat) else {
            return;
        };
        if crate::diff::refresh(&chat, &dir, branched) {
            let _ = d.changed.send(());
        }
    });
}

/// The members who can see `chat`, with their roles, for the agent's intro.
fn sharers(d: &Daemon, chat: &str) -> Vec<(String, Role)> {
    let placed = members::placement(d.chats.lock().unwrap().values().map(|c| &c.info));
    let tree = d.tree.lock().unwrap().clone();
    let members = d.members.lock().unwrap();
    (members.iter())
        .filter(|m| members::can_see(&m.member.scope, &tree, &placed, chat))
        .map(|m| (m.member.name.clone(), m.member.role))
        .collect()
}

fn members_path(port: u16) -> PathBuf {
    state_dir(port).join("members.json")
}

fn load_members(port: u16) -> anyhow::Result<Vec<Stored>> {
    match std::fs::read_to_string(members_path(port)) {
        Ok(t) => serde_json::from_str(&t).context("bad members.json"),
        Err(_) => Ok(vec![]),
    }
}

fn save_members(port: u16, members: &[Stored]) {
    let json = serde_json::to_string_pretty(members).expect("serialize members");
    write_atomic(&members_path(port), &json);
}

/// The remote link for a new member: `None` unless Iroh is on and the daemon has its key.
fn invite_link(d: &Daemon, name: &str, token: &str) -> Option<String> {
    #[cfg(feature = "iroh")]
    if d.settings.iroh {
        let id = crate::remote::id(d.port)?;
        return Some(crate::remote::invite(
            name,
            &id.to_string(),
            token,
            d.settings.relay.as_deref(),
        ));
    }
    let _ = (d, name, token);
    None
}

/// Share `scope` with a new member; returns their name and token (kept only as a hash).
fn add_member(
    d: &Daemon,
    name: String,
    role: Role,
    scope: Scope,
) -> Result<(String, String), String> {
    members::check_name(&name, &d.owner)?;
    let exists = match &scope {
        Scope::Project(id) => d.tree.lock().unwrap().projects.iter().any(|p| p.id == *id),
        Scope::Workspace(id) => d
            .tree
            .lock()
            .unwrap()
            .workspaces
            .iter()
            .any(|w| w.id == *id),
        Scope::Chat(id) => d.chats.lock().unwrap().contains_key(id),
    };
    if !exists {
        return Err(format!("no such {scope:?}"));
    }
    let token = random_hex(16);
    let mut all = d.members.lock().unwrap();
    if all
        .iter()
        .any(|m| m.member.name.eq_ignore_ascii_case(&name))
    {
        return Err(format!("a member is already called {name}"));
    }
    all.push(Stored {
        id: format!("m-{}", random_hex(4)),
        member: Member {
            name: name.clone(),
            role,
            scope,
        },
        token_sha256: members::sha256_hex(&token),
    });
    save_members(d.port, &all);
    drop(all);
    let _ = d.changed.send(());
    Ok((name, token))
}

/// Change a member's role, or kick them (`None`): their token stops working, their queued
/// messages are dropped and their connections close (on `changed`).
// ponytail: `name` keys every row, so a person's several chat shares change or go together;
// per-share control would need row ids in the protocol.
fn set_member(d: &Daemon, name: &str, role: Option<Role>) -> Result<(), String> {
    {
        let mut all = d.members.lock().unwrap();
        if !all.iter().any(|m| m.member.name == name) {
            return Err(format!("no member {name}"));
        }
        match role {
            Some(role) => (all.iter_mut().filter(|m| m.member.name == name))
                .for_each(|m| m.member.role = role),
            None => all.retain(|m| m.member.name != name),
        }
        save_members(d.port, &all);
    }
    // ponytail: a message whose turn the runner already took still runs.
    if role.is_none() {
        let mut chats = d.chats.lock().unwrap();
        for c in chats.values_mut() {
            let gone: Vec<String> = (c.queue.turns.iter())
                .filter(|t| t.by.as_deref() == Some(name) && c.gate.taken.as_ref() != Some(&t.id))
                .map(|t| t.id.clone())
                .collect();
            if gone.is_empty() {
                continue;
            }
            c.queue.turns.retain(|t| !gone.contains(&t.id));
            c.gate.held.retain(|id, _| !gone.contains(id));
            save_queue(&queue_path(d.port, &c.info.id), &c.queue);
            for id in gone {
                push(d.port, c, Event::Unqueued { id });
            }
            c.wake.notify_one();
        }
    }
    let _ = d.changed.send(());
    Ok(())
}

fn invites_path(port: u16) -> PathBuf {
    state_dir(port).join("invites.json")
}

fn load_invites(port: u16) -> anyhow::Result<Vec<Invite>> {
    match std::fs::read_to_string(invites_path(port)) {
        Ok(t) => serde_json::from_str(&t).context("bad invites.json"),
        Err(_) => Ok(vec![]),
    }
}

fn save_invites(d: &Daemon) {
    let json = serde_json::to_string_pretty(&*d.invites.lock().unwrap()).expect("serialize");
    write_atomic(&invites_path(d.port), &json);
}

/// The machine's name in links: the owner's, without what `#d=` can't hold.
fn machine_name(owner: &str) -> String {
    let ok = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
    owner
        .chars()
        .map(|c| if ok(&c) { c } else { '-' })
        .collect()
}

/// A guest's link: the hosted page over Iroh, else the local web UI. The invite secret rides
/// in the token slot; `chat=` names what it opens.
fn invite_url(d: &Daemon, secret: &str, chat: &str) -> String {
    let machine = machine_name(&d.owner);
    #[cfg(feature = "iroh")]
    if d.settings.iroh
        && let Some(id) = crate::remote::id(d.port)
    {
        let relay = d.settings.relay.as_deref();
        let link = crate::remote::invite(&machine, &id.to_string(), secret, relay);
        return format!("{link}&chat={machine}/{chat}");
    }
    let port = d.port;
    format!("http://localhost:3000/#d={machine}:{port}:{secret}&chat={machine}/{chat}")
}

/// A new link for `chat`, valid for a week; returns the chat and the link (the secret is shown
/// once, only its hash is kept).
fn create_invite(d: &Daemon, chat: String, role: Role) -> Result<(String, String), String> {
    if !d.chats.lock().unwrap().contains_key(&chat) {
        return Err(format!("no chat {chat}"));
    }
    let secret = format!("{}{}", invite::PREFIX, random_hex(16));
    let now = invite::now();
    {
        let mut all = d.invites.lock().unwrap();
        all.retain(|i| i.live(now));
        all.push(Invite {
            id: format!("i-{}", random_hex(4)),
            chat: chat.clone(),
            role,
            secret_sha256: members::sha256_hex(&secret),
            expires: now + invite::TTL,
        });
    }
    save_invites(d);
    let link = invite_url(d, &secret, &chat);
    Ok((chat, link))
}

/// What a guest's page shows before they sign in.
fn invite_offer(d: &Daemon, id: &str) -> ServerMsg {
    let found = (d.invites.lock().unwrap().iter())
        .find(|i| i.id == id)
        .map(|i| (i.chat.clone(), i.role));
    let Some((chat, role)) = found else {
        return error("this invite expired or was revoked".into());
    };
    let name = (d.chats.lock().unwrap().get(&chat)).map(|c| c.info.name.clone());
    ServerMsg::Invite {
        protocol: crate::proto::PROTOCOL_VERSION,
        chat_name: name.filter(|n| !n.is_empty()).unwrap_or(chat),
        role,
    }
}

/// A guest's GitHub sign-in: the code to enter, then, once they authorize, their member token.
async fn join(d: Daemon, id: String, out: mpsc::UnboundedSender<ServerMsg>) {
    let signed_in = async {
        let code = invite::device_code().await?;
        let _ = out.send(ServerMsg::JoinCode {
            user_code: code.user_code.clone(),
            verification_uri: code.verification_uri.clone(),
        });
        let login = invite::sign_in(&code).await?;
        join_as(&d, &id, &login)
    };
    let _ = out.send(match signed_in.await {
        Ok((name, token)) => ServerMsg::Joined { token, name },
        Err(e) => error(e),
    });
}

/// Make `login` a member of the invite's chat; returns their name and a new token. A login
/// that already has a share for this chat gets a fresh token on it, not a second row (the
/// old token stops working).
fn join_as(d: &Daemon, id: &str, login: &str) -> Result<(String, String), String> {
    let found = (d.invites.lock().unwrap().iter())
        .find(|i| i.id == id && i.live(invite::now()))
        .cloned();
    let found = found.ok_or("this invite expired or was revoked")?;
    members::check_name(login, &d.owner)
        .map_err(|e| format!("GitHub login {login} can't be a name here: {e}"))?;
    if !d.chats.lock().unwrap().contains_key(&found.chat) {
        return Err(format!("no chat {}", found.chat));
    }
    let token = random_hex(16);
    let hash = members::sha256_hex(&token);
    let mut all = d.members.lock().unwrap();
    let scope = Scope::Chat(found.chat.clone());
    let named = |m: &Stored| m.member.name.eq_ignore_ascii_case(login);
    // A login can't take over a name the owner gave to a project or workspace share.
    if all
        .iter()
        .any(|m| named(m) && !matches!(m.member.scope, Scope::Chat(_)))
    {
        return Err(format!("{login} is already a member"));
    }
    let name = match all.iter_mut().find(|m| named(m) && m.member.scope == scope) {
        Some(m) => {
            m.token_sha256 = hash;
            m.member.name.clone()
        }
        None => {
            all.push(Stored {
                id: format!("m-{}", random_hex(4)),
                member: Member {
                    name: login.into(),
                    role: found.role,
                    scope,
                },
                token_sha256: hash,
            });
            login.into()
        }
    };
    save_members(d.port, &all);
    drop(all);
    let _ = d.changed.send(());
    Ok((name, token))
}

fn tree_path(port: u16) -> PathBuf {
    state_dir(port).join("projects.json")
}

fn load_tree(port: u16) -> anyhow::Result<Tree> {
    match std::fs::read_to_string(tree_path(port)) {
        Ok(t) => serde_json::from_str(&t).context("bad projects.json"),
        Err(_) => Ok(Tree::default()), // first start
    }
}

fn save_tree(port: u16, tree: &Tree) {
    let json = serde_json::to_string_pretty(tree).expect("serialize tree");
    write_atomic(&tree_path(port), &json);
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

fn refresh_name(
    d: &Daemon,
    chat: &str,
    out: &mpsc::UnboundedSender<ServerMsg>,
) -> Result<(), String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    if c.name_request.is_some() {
        return Err("a session name is already being generated".into());
    }
    let messages = recent_name_context(&c.log);
    if messages.is_empty() {
        return Err("no messages to generate a session name from".into());
    }
    let prompt = format!(
        "Give the best two-word title for the current task in this coding conversation. \
         Give more weight to the latest user request. Reply with the two words only.\n\n{messages}"
    );
    start_naming(d, c, prompt, Some(out.clone()));
    Ok(())
}

fn recent_name_context(log: &[Event]) -> String {
    let mut users = 0;
    let mut assistants = 0;
    let mut messages = Vec::new();
    for event in log.iter().rev() {
        let (role, text, count) = match event {
            Event::User { text, .. } if users < 2 => ("User", text, &mut users),
            Event::Text { text } if assistants < 2 => ("Assistant", text, &mut assistants),
            _ => continue,
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let excerpt: String = text.chars().take(500).collect();
        messages.push(format!("{role}: {excerpt}"));
        *count += 1;
        if users == 2 && assistants == 2 {
            break;
        }
    }
    messages.reverse();
    messages.join("\n\n")
}

fn start_naming(
    d: &Daemon,
    c: &mut Chat,
    prompt: String,
    out: Option<mpsc::UnboundedSender<ServerMsg>>,
) {
    let request = Arc::new(c.info.name.clone());
    c.name_request = Some(request.clone());
    let d = d.clone();
    let chat = c.info.id.clone();
    tokio::spawn(async move {
        let result = match infer_name(&prompt).await {
            Some(name) => set_name_if_current(&d, &chat, &name, Some(&request)),
            None => Err(format!("could not generate a session name for chat {chat}")),
        };
        if let Some(c) = d.chats.lock().unwrap().get_mut(&chat)
            && c.name_request
                .as_ref()
                .is_some_and(|r| Arc::ptr_eq(r, &request))
        {
            c.name_request = None;
        }
        if let Err(message) = result {
            if let Some(out) = out {
                let _ = out.send(error(message));
            } else {
                eprintln!("faden: {message}");
            }
        }
    });
}

async fn infer_name(prompt: &str) -> Option<String> {
    let mut claude = tokio::process::Command::new("claude");
    claude
        .args([
            "-p",
            "--model",
            "haiku",
            "--tools",
            "",
            "--strict-mcp-config",
            prompt,
        ])
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT");
    match request_title(claude).await {
        Some(name) => Some(name),
        None => {
            let mut codex = tokio::process::Command::new("codex");
            codex.args([
                "exec",
                "--model",
                "gpt-6-luna",
                "--sandbox",
                "read-only",
                "--ephemeral",
                "--ignore-user-config",
                "--skip-git-repo-check",
                "--disable",
                "shell_tool",
                "--disable",
                "hooks",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "model_reasoning_effort=\"low\"",
                prompt,
            ]);
            request_title(codex).await
        }
    }
}

async fn request_title(mut command: tokio::process::Command) -> Option<String> {
    // Run away from the chat's repo so its instructions and hooks don't affect naming.
    command
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    clean_title(&String::from_utf8_lossy(&out.stdout))
}

/// Models sometimes wrap the title in markdown (`**Fix Login**`); keep plain words.
fn clean_title(reply: &str) -> Option<String> {
    let name = reply.trim();
    if name.lines().count() != 1 {
        return None;
    }
    let words: Vec<&str> = name
        .split_whitespace()
        .map(|w| w.trim_matches(|c| matches!(c, '*' | '_' | '`' | '#' | '"')))
        .filter(|w| !w.is_empty())
        .collect();
    let name = words.join(" ");
    (words.len() == 2 && name.chars().count() <= 60).then_some(name)
}

/// Retitle a chat; the branch of a worktree it works in alone follows, if it was named after it.
pub fn set_name(d: &Daemon, chat: &str, name: &str) -> Result<String, String> {
    set_name_if_current(d, chat, name, None)
}

fn set_name_if_current(
    d: &Daemon,
    chat: &str,
    name: &str,
    expected: Option<&Arc<String>>,
) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err("a name has 1 to 60 characters".into());
    }
    let (old, ws) = {
        let mut chats = d.chats.lock().unwrap();
        let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
        if let Some(request) = expected
            && (c.info.name != **request
                || !c
                    .name_request
                    .as_ref()
                    .is_some_and(|r| Arc::ptr_eq(r, request)))
        {
            return Err("chat title changed during naming".into());
        }
        c.name_request = None;
        c.info.auto_name = false;
        let old = std::mem::replace(&mut c.info.name, name.to_string());
        let ws = c.info.workspace.clone();
        let alone = alone(&chats, chat, ws.as_deref());
        save(d.port, &chats);
        (old, ws.filter(|_| alone))
    };
    if let Some(ws) = ws {
        rename_branch(d, &ws, &slug(&old), &slug(name));
    }
    let _ = d.changed.send(());
    Ok(format!("renamed to {name}"))
}

#[derive(Clone, Copy)]
pub enum StatusUpdate {
    Agent(ChatStatus),
    Override(Option<ChatStatus>),
}

pub fn set_status(d: &Daemon, chat: &str, update: StatusUpdate) -> Result<bool, String> {
    let mut chats = d.chats.lock().unwrap();
    let c = chats.get_mut(chat).ok_or(format!("no chat {chat}"))?;
    if c.info.archived || c.info.watch {
        return Err(format!("chat {chat} is read-only"));
    }
    let (field, next) = match update {
        StatusUpdate::Agent(status) => (&mut c.info.status, Some(status)),
        StatusUpdate::Override(status) => (&mut c.info.status_override, status),
    };
    let previous = std::mem::replace(field, next);
    let overridden = c.info.status_override.is_some();
    if previous == next {
        return Ok(overridden);
    }
    if let Err(e) = persist_chats(d.port, &chats) {
        let info = &mut chats.get_mut(chat).unwrap().info;
        match update {
            StatusUpdate::Agent(_) => info.status = previous,
            StatusUpdate::Override(_) => info.status_override = previous,
        }
        return Err(format!("{e:#}"));
    }
    let _ = d.changed.send(());
    Ok(overridden)
}

/// Is `chat` the only unarchived chat in workspace `ws`?
fn alone(chats: &HashMap<String, Chat>, chat: &str, ws: Option<&str>) -> bool {
    !chats
        .values()
        .any(|o| o.info.id != chat && o.info.workspace.as_deref() == ws && !o.info.archived)
}

/// Follow a `git branch -m` done outside faden: the workspace record, and the title of a lone
/// chat that was still named after the branch. Switching to another branch is not followed:
/// `DeleteWorkspace` force-deletes the recorded one.
/// Remember a PR of the workspace's repo that a command printed, unless the workspace has one.
// ponytail: a heuristic for agents that work elsewhere; the first URL printed wins.
fn note_pr(d: &Daemon, ws: &str, output: &str) {
    let mut tree = d.tree.lock().unwrap();
    let Some(w) = tree
        .workspace(ws)
        .filter(|w| w.pr.is_none() && w.branch.is_some())
    else {
        return;
    };
    let Some(repo) = (tree.projects.iter().find(|p| p.id == w.project))
        .and_then(|p| tree.repos.iter().find(|r| p.repos.contains(&r.id)))
        .and_then(|r| github_of(&r.path))
    else {
        return;
    };
    let Some(url) = github::pr_urls(output, &repo).into_iter().next() else {
        return;
    };
    if let Some(w) = tree.workspaces.iter_mut().find(|w| w.id == ws) {
        w.pr = Some(url);
        save_tree(d.port, &tree);
        let _ = d.changed.send(());
    }
}

fn sync_branch(d: &Daemon, ws: &str) {
    let (from, to) = {
        let mut tree = d.tree.lock().unwrap();
        let Some(w) = tree.workspaces.iter_mut().find(|w| w.id == ws) else {
            return;
        };
        let Some(from) = w.branch.clone() else { return };
        let Ok(to) = git(&w.path, &["branch", "--show-current"]) else {
            return;
        };
        if to.is_empty() || to == from {
            return;
        }
        // The reflog moves with a renamed branch and records each rename.
        let log = git(&w.path, &["reflog", "show", "--format=%gs", &to, "--"]);
        let renamed = format!("Branch: renamed refs/heads/{from} to ");
        if !log.is_ok_and(|l| l.lines().any(|l| l.starts_with(&renamed))) {
            return;
        }
        w.branch = Some(to.clone());
        w.name = to.clone();
        save_tree(d.port, &tree);
        (from, to)
    };
    let named_after_it = {
        let chats = d.chats.lock().unwrap();
        chats
            .values()
            .find(|c| {
                c.info.workspace.as_deref() == Some(ws)
                    && !c.info.archived
                    && slug(&c.info.name) == from
                    && alone(&chats, &c.info.id, Some(ws))
            })
            .map(|c| c.info.id.clone())
    };
    if let Some(chat) = named_after_it {
        let _ = set_name(d, &chat, &to); // a name over 60 characters is not taken
    }
    let _ = d.changed.send(());
}

/// Rename workspace `ws`'s branch `from` to `to`, if it is still `from` and `to` is free.
/// The folder keeps its name: the agent already runs in it.
fn rename_branch(d: &Daemon, ws: &str, from: &str, to: &str) {
    if check_name(to).is_err() || from == to {
        return;
    }
    let mut tree = d.tree.lock().unwrap();
    let Some(w) = tree.workspaces.iter_mut().find(|w| w.id == ws) else {
        return;
    };
    if w.branch.as_deref() != Some(from) || git(&w.path, &["branch", "-m", from, to]).is_err() {
        return;
    }
    w.branch = Some(to.into());
    w.name = to.into();
    save_tree(d.port, &tree);
}

/// Default chat and branch names, two words in the spirit of the Culture's ship names.
const SHIP_NAMES: &[&str] = &[
    "Tactful Silence",
    "Mild Peril",
    "Measured Response",
    "Strictly Speaking",
    "Cautious Enthusiasm",
    "Hindsight Pending",
    "Polite Insistence",
    "Elegant Sufficiency",
    "Unreasonable Calm",
    "Quiet Confidence",
    "Plausible Deniability",
    "Benign Neglect",
    "Studied Indifference",
    "Reasonable Doubt",
    "Gentle Persuasion",
    "Acceptable Losses",
    "Limited Patience",
    "Ironic Detachment",
    "Casual Brilliance",
    "Feigned Surprise",
    "Deliberate Ambiguity",
    "Considered Opinion",
    "Restrained Glee",
    "Tactical Modesty",
    "Unsolicited Advice",
    "Graceful Exit",
    "Fond Exasperation",
    "Mild Disapproval",
    "Second Opinion",
    "Slight Overkill",
    "Wry Amusement",
    "Polite Fiction",
    "Calculated Charm",
    "Patient Malice",
    "Bemused Tolerance",
    "Courteous Refusal",
    "Gradual Enlightenment",
    "Minimal Fuss",
    "Selective Memory",
    "Quiet Triumph",
];

/// A ship name no chat has yet, while any are left.
fn ship_name(chats: &HashMap<String, Chat>) -> String {
    let free: Vec<&str> = SHIP_NAMES
        .iter()
        .copied()
        .filter(|n| chats.values().all(|c| c.info.name != *n))
        .collect();
    let pool = if free.is_empty() { SHIP_NAMES } else { &free };
    let i = u32::from_str_radix(&random_hex(4), 16).expect("hex") as usize;
    pool[i % pool.len()].to_string()
}

/// "Mild Peril" → "mild-peril": a chat name as a branch and folder name.
fn slug(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    s.split('-')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Token comparison in time independent of where the strings differ.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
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
    #[test]
    fn clean_title_strips_markdown() {
        assert_eq!(clean_title("**Fix Login**\n").as_deref(), Some("Fix Login"));
        assert_eq!(clean_title("`Fix` _Login_").as_deref(), Some("Fix Login"));
        assert_eq!(clean_title("\"Fix Login\"").as_deref(), Some("Fix Login"));
        assert_eq!(clean_title("one").as_deref(), None);
    }

    use super::*;

    #[test]
    fn workspace_prompt_names_path_and_branch() {
        let mut w = Workspace {
            id: "w".into(),
            project: "p".into(),
            name: "x".into(),
            branch: None,
            path: "/tmp/wt".into(),
            parent_chat: None,
            trial: None,
            pr: None,
        };
        assert_eq!(workspace_prompt(&w), None); // a main checkout
        w.branch = Some("feat".into());
        let text = workspace_prompt(&w).unwrap();
        assert!(text.starts_with(
            "You are in a Faden workspace: worktree /tmp/wt, branch feat. Do all work"
        ));
    }

    #[test]
    fn name_context_keeps_recent_messages_in_order_and_caps_excerpts() {
        let user = |text: &str| Event::User {
            id: String::new(),
            text: text.into(),
            from: None,
            attention: false,
            by: None,
        };
        let assistant = |text: &str| Event::Text { text: text.into() };
        let long = "é".repeat(500);
        let log = [
            user("old request"),
            user("earlier request"),
            assistant("old reply"),
            assistant("earlier reply"),
            user("latest request"),
            assistant(&format!("{long}truncated")),
            assistant(" "),
            Event::ToolFinished {
                id: String::new(),
                output: "tool output".into(),
                is_error: false,
            },
        ];
        assert_eq!(
            recent_name_context(&log),
            format!(
                "User: earlier request\n\nAssistant: earlier reply\n\nUser: latest request\n\nAssistant: {long}"
            )
        );
    }

    #[test]
    fn start_only_archived_or_stopped() {
        let mut i = info("a", None, true);
        assert!(!wants_start(&i));
        i.running = false;
        assert!(wants_start(&i));
        i.watch = true;
        assert!(!wants_start(&i));
        i.archived = true;
        assert!(wants_start(&i));
    }

    fn info(id: &str, parent: Option<&str>, running: bool) -> ChatInfo {
        ChatInfo {
            id: id.into(),
            name: id.into(),
            harness: Harness::Claude,
            switching: None,
            session: None,
            model: None,
            permission_mode: "auto".into(),
            cwd: "/".into(),
            workspace: None,
            parent: parent.map(Into::into),
            status: None,
            status_override: None,
            running,
            busy: false,
            waiting: false,
            archived: false,
            auto_name: false,
            watch: false,
            conductor: false,
            handoff: false,
            fork_from: None,
            todos: vec![],
            commands: vec![],
        }
    }

    #[test]
    fn spawn_limits() {
        let s = Settings {
            max_subagents: 2,
            max_depth: 2,
            ..Default::default()
        };
        let all = [
            info("root", None, true),
            info("a", Some("root"), true),
            info("b", Some("root"), false), // stopped: doesn't count
            info("a1", Some("a"), true),
        ];
        let chats: HashMap<&str, &ChatInfo> = all.iter().map(|c| (c.id.as_str(), c)).collect();
        assert_eq!(check_spawn(&chats, "root", Harness::Claude, &s), Ok(())); // 1 running child
        assert_eq!(check_spawn(&chats, "a", Harness::Claude, &s), Ok(())); // depth 2
        assert!(
            check_spawn(&chats, "a1", Harness::Claude, &s)
                .unwrap_err()
                .contains("depth")
        ); // depth 3
        assert!(check_spawn(&chats, "nope", Harness::Claude, &s).is_err());
        let full = Settings {
            max_subagents: 1,
            ..s
        };
        assert!(
            check_spawn(&chats, "root", Harness::Claude, &full)
                .unwrap_err()
                .contains("max_subagents")
        );
    }

    #[test]
    fn detach_frees_the_parent() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        for mut i in [info("root", None, true), info("kid", Some("root"), true)] {
            i.workspace = Some(i.id.clone());
            let chat = Chat {
                info: i.clone(),
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            };
            d.chats.lock().unwrap().insert(i.id, chat);
        }
        d.tree.lock().unwrap().workspaces = vec![Workspace {
            id: "kid".into(),
            project: "p".into(),
            name: "kid".into(),
            branch: Some("kid".into()),
            path: "/kid".into(),
            parent_chat: Some("root".into()),
            trial: None,
            pr: None,
        }];
        let one = Settings {
            max_subagents: 1,
            ..Default::default()
        };
        let may_spawn = || {
            let chats = d.chats.lock().unwrap();
            let infos = chats.iter().map(|(k, c)| (k.as_str(), &c.info)).collect();
            check_spawn(&infos, "root", Harness::Claude, &one)
        };
        assert!(may_spawn().is_err());
        detach_chat(&d, "kid").unwrap();
        assert_eq!(d.chats.lock().unwrap()["kid"].info.parent, None);
        assert_eq!(d.tree.lock().unwrap().workspaces[0].parent_chat, None);
        assert_eq!(may_spawn(), Ok(()));
        let refused = notify_parent(&d, "kid", "done", true, false).unwrap_err();
        assert!(refused.contains("no parent"));
        assert!(detach_chat(&d, "kid").is_err());
        assert!(detach_chat(&d, "nope").is_err());
    }

    #[test]
    fn a_peer_is_not_told_to_report_or_merge() {
        let brief = |peer| brief("root", peer, Path::new("/ws/x"), "x", "do it");
        let (peer, sub) = (brief(true), brief(false));
        assert!(sub.contains("notify_parent") && sub.contains("you own that merge"));
        assert!(!peer.contains("notify_parent") && !peer.contains("you own that merge"));
        assert!(peer.contains("wait for the human") && peer.ends_with("Task:\ndo it"));
    }

    #[test]
    fn ship_names_are_two_words_and_valid_branches() {
        for n in SHIP_NAMES {
            assert_eq!(n.split(' ').count(), 2, "{n}");
            check_name(&slug(n)).unwrap();
        }
        assert_eq!(slug("Fix  the Login-Bug!"), "fix-the-login-bug");
    }

    #[test]
    fn ship_name_picks_a_free_one() {
        let chat = |name: &str| {
            let mut i = info(name, None, true);
            i.name = name.into();
            Chat {
                info: i,
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            }
        };
        let mut chats: HashMap<String, Chat> = SHIP_NAMES[1..]
            .iter()
            .map(|n| (n.to_string(), chat(n)))
            .collect();
        assert_eq!(ship_name(&chats), SHIP_NAMES[0]);
        chats.insert("x".into(), chat(SHIP_NAMES[0])); // all taken: any name will do
        assert!(SHIP_NAMES.contains(&ship_name(&chats).as_str()));
    }

    #[test]
    fn take_over_waits_for_the_terminal_to_close() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        let mut mirror = info("w", None, true);
        mirror.watch = true;
        d.chats.lock().unwrap().insert(
            "w".into(),
            Chat {
                info: mirror,
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            },
        );
        assert!(
            take_over(&d, "w", false)
                .unwrap_err()
                .contains("close it there first")
        );
        assert!(take_over(&d, "nope", false).is_err());
    }

    #[tokio::test]
    async fn switch_keeps_the_chat_queue_and_live_subscription() {
        for route in HARNESS_SWITCHES {
            check_switch(route.from, route.to).await;
        }
    }

    async fn check_switch(from: Harness, to: Harness) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = state_dir(port);
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("events")).unwrap();
        std::fs::create_dir(dir.join("queue")).unwrap();
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port,
            changed: broadcast::channel(8).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        let mut original = info("switch", None, true);
        original.cwd = dir.join("absent"); // the incoming runner fails without opening either CLI
        original.harness = from;
        original.session = Some("original-session".into());
        original.model = Some("original-model".into());
        original.workspace = Some("project".into());
        let (live, mut events) = broadcast::channel(8);
        let first = Event::Text {
            text: "Original transcript".into(),
        };
        let c = Chat {
            info: original,
            name_request: None,
            log: vec![first.clone()],
            live,
            wake: Default::default(),
            gate: Gate::default(),
            queue: Queue::default(),
            approvals: HashMap::new(),
            token: "old-token".into(),
        };
        d.chats.lock().unwrap().insert("switch".into(), c);

        switch_harness(&d, "switch", to).unwrap();
        assert!(switch_harness(&d, "switch", to).is_err());
        enqueue(
            &d,
            "switch",
            Turn {
                id: "next".into(),
                text: "next turn".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d.chats.lock().unwrap()["switch"].info.harness, from);
        runner_stopped(&d, "switch", "old-token", None);

        let (seq, event) = events.recv().await.unwrap();
        assert_eq!(seq, 2);
        assert!(matches!(event, Event::Queued { .. }));
        assert_eq!(
            events.recv().await.unwrap(),
            (3, Event::HarnessChanged { from, to })
        );
        assert!(matches!(
            events.recv().await.unwrap(),
            (4, Event::Stopped { .. })
        ));
        {
            let chats = d.chats.lock().unwrap();
            let c = &chats["switch"];
            assert_eq!(c.info.harness, to);
            assert_eq!(c.info.switching, Some(to)); // a failed launch is retryable
            assert_eq!(c.info.session, None);
            assert_eq!(c.info.model, None);
            assert_eq!(c.info.workspace.as_deref(), Some("project"));
            assert_eq!(c.log[0], first);
            assert_eq!(c.queue.turns[0].id, "next");
            assert!(!c.info.running);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_and_branches_follow_each_other() {
        let wt = std::env::temp_dir().join(format!("faden-name-{}", random_hex(4)));
        std::fs::create_dir_all(&wt).unwrap();
        let g = |a: &[&str]| {
            let c = [
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ];
            git(&wt, &[&c[..], a].concat()).unwrap()
        };
        g(&["init", "-q", "-b", "model-selection"]);
        g(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        d.tree.lock().unwrap().workspaces = vec![Workspace {
            id: "w".into(),
            project: "p".into(),
            name: "model-selection".into(),
            branch: Some("model-selection".into()),
            path: wt.clone(),
            parent_chat: None,
            trial: None,
            pr: None,
        }];
        let add = |id: &str, name: &str| {
            let mut i = info(id, None, true);
            i.name = name.into();
            i.workspace = Some("w".into());
            let chat = Chat {
                info: i,
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            };
            d.chats.lock().unwrap().insert(id.into(), chat);
        };
        let name = || d.chats.lock().unwrap()["a"].info.name.clone();
        let recorded = || d.tree.lock().unwrap().workspaces[0].branch.clone().unwrap();
        add("a", "Model Selection");

        // Title → branch.
        assert!(set_name(&d, "a", "  ").is_err());
        assert!(set_name(&d, "a", &"x".repeat(61)).is_err());
        assert!(set_name(&d, "nope", "x").is_err());
        set_name(&d, "a", " Basic Design ").unwrap();
        assert_eq!(name(), "Basic Design");
        assert_eq!(recorded(), "basic-design");
        assert_eq!(g(&["branch", "--show-current"]), "basic-design");

        // Branch → title, also across two renames between looks.
        g(&["branch", "-m", "styling"]);
        g(&["branch", "-m", "ui-styling"]);
        sync_branch(&d, "w");
        assert_eq!(
            (name(), recorded()),
            ("ui-styling".into(), "ui-styling".into())
        );

        // A switch is not a rename.
        g(&["switch", "-q", "-c", "other"]);
        sync_branch(&d, "w");
        assert_eq!(recorded(), "ui-styling");
        g(&["switch", "-q", "ui-styling"]);

        // A chosen title stays.
        d.chats.lock().unwrap().get_mut("a").unwrap().info.name = "Sidebar polish".into();
        g(&["branch", "-m", "polish"]);
        sync_branch(&d, "w");
        assert_eq!(
            (name(), recorded()),
            ("Sidebar polish".into(), "polish".into())
        );

        // A shared worktree: neither direction moves the other.
        add("b", "b");
        d.chats.lock().unwrap().get_mut("a").unwrap().info.name = "polish".into();
        set_name(&d, "a", "Shared").unwrap();
        assert_eq!(recorded(), "polish");
        d.chats.lock().unwrap().get_mut("a").unwrap().info.name = "polish".into();
        g(&["branch", "-m", "shared-work"]);
        sync_branch(&d, "w");
        assert_eq!(
            (name(), recorded()),
            ("polish".into(), "shared-work".into())
        );
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[test]
    fn delete_workspace_refuses_dirty_then_removes_worktree_and_branch() {
        let base = std::env::temp_dir().join(format!("faden-del-{}", random_hex(4)));
        let (m, wt) = (base.join("m"), base.join("wt"));
        std::fs::create_dir_all(&m).unwrap();
        let g = |dir: &Path, a: &[&str]| {
            let c = [
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ];
            git(dir, &[&c[..], a].concat()).unwrap()
        };
        g(&m, &["init", "-q"]);
        g(&m, &["commit", "-q", "--allow-empty", "-m", "init"]);
        g(
            &m,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );
        g(&wt, &["commit", "-q", "--allow-empty", "-m", "unmerged"]);
        let ws = |id: &str, branch: Option<&str>, path: &Path| Workspace {
            id: id.into(),
            project: "p".into(),
            name: id.into(),
            branch: branch.map(Into::into),
            path: path.into(),
            parent_chat: None,
            trial: None,
            pr: None,
        };
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        d.tree.lock().unwrap().workspaces = vec![ws("main", None, &m), ws("w", Some("feat"), &wt)];
        assert!(delete_workspace(&d, "main").is_err());
        std::fs::write(wt.join("x"), "").unwrap();
        assert!(
            delete_workspace(&d, "w")
                .unwrap_err()
                .contains("uncommitted")
        );
        std::fs::remove_file(wt.join("x")).unwrap();
        delete_workspace(&d, "w").unwrap();
        assert!(!wt.exists());
        assert!(g(&m, &["branch", "--list", "feat"]).is_empty());
        assert_eq!(d.tree.lock().unwrap().workspaces.len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn left_text_names_uncommitted_files_and_unmerged_commits() {
        let base = std::env::temp_dir().join(format!("faden-left-{}", random_hex(4)));
        let (m, wt) = (base.join("m"), base.join("wt"));
        std::fs::create_dir_all(&m).unwrap();
        let g = |dir: &Path, a: &[&str]| {
            let c = ["-c", "user.name=t", "-c", "user.email=t@t"];
            git(dir, &[&c[..], &["-c", "commit.gpgsign=false"], a].concat()).unwrap()
        };
        g(&m, &["init", "-q"]);
        g(&m, &["commit", "-q", "--allow-empty", "-m", "init"]);
        g(
            &m,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );
        assert_eq!(left_text(&wt), None);
        g(&wt, &["commit", "-q", "--allow-empty", "-m", "a"]);
        g(&wt, &["commit", "-q", "--allow-empty", "-m", "b"]);
        std::fs::write(wt.join("x"), "").unwrap();
        assert_eq!(
            left_text(&wt).unwrap(),
            "1 uncommitted file, 2 unmerged commits"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn end_terminal_refuses_conductor() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        let mut mirror = info("c", None, true);
        (mirror.watch, mirror.conductor) = (true, true);
        d.chats.lock().unwrap().insert(
            "c".into(),
            Chat {
                info: mirror,
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            },
        );
        assert!(
            end_terminal(&d, "c")
                .await
                .unwrap_err()
                .contains("Conductor")
        );
        d.chats.lock().unwrap().get_mut("c").unwrap().info.running = false;
        assert_eq!(end_terminal(&d, "c").await, Ok(())); // already closed: nothing to end
        assert!(end_terminal(&d, "nope").await.is_err());
    }

    #[tokio::test]
    async fn held_messages_wait_and_edits_apply() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        let wake: Arc<tokio::sync::Notify> = Default::default();
        let chat = Chat {
            info: ChatInfo {
                status: Some(ChatStatus::Backlog),
                ..info("q", None, true)
            },
            name_request: None,
            log: vec![],
            live: broadcast::channel(8).0,
            wake: wake.clone(),
            gate: Gate::default(),
            queue: Queue::default(),
            approvals: HashMap::new(),
            token: String::new(),
        };
        d.chats.lock().unwrap().insert("q".into(), chat);
        let mut inbox = Inbox {
            d: d.clone(),
            chat: "q".into(),
            wake,
        };
        let soon = Duration::from_millis(50);
        let turn = |id: &str, text: &str| Turn {
            id: id.into(),
            text: text.into(),
            from: None,
            attention: false,
            by: None,
            notes: vec![],
        };
        enqueue(&d, "q", turn("m1", "one")).unwrap();
        enqueue(&d, "q", turn("m2", "two")).unwrap();
        assert_eq!(
            d.chats.lock().unwrap()["q"].info.status,
            Some(ChatStatus::Backlog)
        );
        hold(&d, None, "q", "m1").unwrap();
        assert!(tokio::time::timeout(soon, inbox.recv()).await.is_err()); // m1 held, m2 waits behind it
        edit(&d, None, "q", "m1", Some("uno".into())).unwrap();
        assert_eq!(inbox.recv().await.unwrap().text, "uno");
        assert!(hold(&d, None, "q", "m1").is_err()); // handed to the runner: too late
        record(
            &d,
            "q",
            Event::User {
                id: "m1".into(),
                text: "uno".into(),
                from: None,
                attention: false,
                by: None,
            },
        );
        assert_eq!(
            d.chats.lock().unwrap()["q"].info.status,
            Some(ChatStatus::InProgress)
        );
        unqueue(&d, None, "q", "m2").unwrap();
        assert!(tokio::time::timeout(soon, inbox.recv()).await.is_err()); // nothing left
        d.chats.lock().unwrap().remove("q");
    }

    #[tokio::test]
    async fn approval_is_answered_once() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        let (live, mut events) = broadcast::channel(8);
        let chat = Chat {
            info: info("a", None, true),
            name_request: None,
            log: vec![],
            live,
            wake: Default::default(),
            gate: Gate::default(),
            queue: Queue::default(),
            approvals: HashMap::new(),
            token: String::new(),
        };
        d.chats.lock().unwrap().insert("a".into(), chat);
        let human = async {
            let (_, Event::ApprovalRequested { id, .. }) = events.recv().await.unwrap() else {
                panic!("expected a request");
            };
            assert!(d.chats.lock().unwrap()["a"].info.waiting);
            assert_eq!(approve(&d, "a", &id, Some(Value::Null)), Ok(()));
            assert!(approve(&d, "a", &id, None).is_err()); // already answered
            assert!(approve(&d, "a", "nope", Some(Value::Null)).is_err());
        };
        let ask = request_approval(&d, "a", "Bash".into(), Value::Null);
        let (allowed, ()) = tokio::join!(ask, human);
        assert!(allowed.is_some());
        assert!(!d.chats.lock().unwrap()["a"].info.waiting);
        let log = &d.chats.lock().unwrap()["a"].log;
        assert!(matches!(
            log.last(),
            Some(Event::ApprovalResolved { allow: true, .. })
        ));
    }

    #[tokio::test]
    async fn a_stale_agent_write_is_refused_once() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        let chat = Chat {
            info: info("t", None, true),
            name_request: None,
            log: vec![],
            live: broadcast::channel(8).0,
            wake: Default::default(),
            gate: Gate::default(),
            queue: Queue::default(),
            approvals: HashMap::new(),
            token: String::new(),
        };
        d.chats.lock().unwrap().insert("t".into(), chat);
        let list = |titles: &[&str]| {
            serde_json::json!(
                titles
                    .iter()
                    .map(|t| serde_json::json!({"title": t, "status": "open"}))
                    .collect::<Vec<_>>()
            )
        };
        set_todos(&d, "t", list(&["a"])).unwrap();
        let add = |t: &str| TodoOp::Add { title: t.into() };
        edit_todo(&d, "t", &add("b")).unwrap();
        edit_todo(&d, "t", &TodoOp::Delete { title: "a".into() }).unwrap();
        // The agent writes without having seen the edits: refused, with the list as it is now.
        let refused = set_todos(&d, "t", list(&["a", "c"])).unwrap_err();
        assert!(
            refused.starts_with("not saved")
                && refused.contains(r#"[{"title":"b","status":"open"}]"#)
        );
        // It has seen them now; its merged write goes through.
        set_todos(&d, "t", list(&["b", "c"])).unwrap();
        let chats = d.chats.lock().unwrap();
        let c = &chats["t"];
        assert_eq!(c.info.todos.len(), 2);
        // Both edits in one note.
        assert_eq!(
            c.queue.notes,
            [format!(r#"{TODO_NOTE}added "b"; removed "a""#)]
        );
        assert!(matches!(&c.log[1], Event::Todos { by: Some(h), .. } if h == "human"));
        drop(chats);
        d.chats.lock().unwrap().get_mut("t").unwrap().info.archived = true;
        assert!(edit_todo(&d, "t", &add("x")).is_err());
    }

    #[tokio::test]
    async fn agent_status_tool_uses_its_own_chat_token() {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        for id in ["one", "two"] {
            let chat = Chat {
                info: ChatInfo {
                    status: Some(ChatStatus::InReview),
                    status_override: Some(ChatStatus::Done),
                    ..info(id, None, true)
                },
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: format!("{id}-token"),
            };
            d.chats.lock().unwrap().insert(id.into(), chat);
        }
        let call = |chat: &str, status: &str| {
            crate::mcp::handle(
                State(d.clone()),
                axum::extract::Path(chat.into()),
                Query(serde_json::from_value(serde_json::json!({"token": "one-token"})).unwrap()),
                axum::Json(serde_json::json!({
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": "set_status", "arguments": {"status": status}},
                })),
            )
        };
        assert_eq!(call("two", "done").await.status(), StatusCode::UNAUTHORIZED);
        for (status, is_error) in [("in_review", false), ("review", true)] {
            let body = axum::body::to_bytes(call("one", status).await.into_body(), 4096)
                .await
                .unwrap();
            let result: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(result["result"]["isError"], is_error);
            if !is_error {
                assert_eq!(
                    result["result"]["content"][0]["text"],
                    "session status saved; a human override is active"
                );
            }
        }
    }

    #[test]
    fn every_saved_chat_is_revived() {
        // Never got a message (no session, no log): starts fresh, not dropped.
        let mut fresh = info("f", None, false);
        fresh.busy = true;
        fresh.waiting = true;
        fresh.status = Some(ChatStatus::InReview);
        fresh.status_override = Some(ChatStatus::Backlog);
        let saved = serde_json::to_string(&fresh).unwrap();
        let mut f = revive(serde_json::from_str(&saved).unwrap());
        assert!(f.running && !f.busy && !f.waiting);
        assert_eq!(f.effective_status(), Some(ChatStatus::Backlog));
        assert!(review_directory(&f, &Tree::default()).is_none());
        f.status_override = None;
        assert_eq!(f.effective_status(), Some(ChatStatus::InReview));
        assert!(review_directory(&f, &Tree::default()).is_some());
        let mut old = info("a", None, true);
        old.archived = true;
        assert!(!revive(old).running);
    }

    #[test]
    fn crowded_tasks_get_a_soft_warning() {
        let todo = |agents: &[&str]| Todo {
            title: "WP5 transport".into(),
            status: crate::event::TodoStatus::Running,
            agents: agents.iter().map(|a| a.to_string()).collect(),
            note: None,
        };
        let mut a = info("c1", Some("p"), true);
        a.name = "transport-choice".into();
        let b = info("c2", Some("p"), true);
        let live = [&a, &b];
        assert_eq!(crowded(&[todo(&["transport-choice", "gone"])], &live), "");
        assert_eq!(
            crowded(&[todo(&["transport-choice", "c2"])], &live),
            "\nnote: \"WP5 transport\" has 2 running agents (transport-choice, c2); keep at most one running per task."
        );
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("faden-{name}-{}", random_hex(4)))
    }

    #[tokio::test]
    async fn preview_resolves_paths_on_the_chat_machine() {
        let cwd = temp("preview");
        std::fs::create_dir(&cwd).unwrap();
        let file = cwd.join("agent output.txt");
        std::fs::write(&file, b"hello\n").unwrap();
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(1).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        d.tree.lock().unwrap().repos = vec![crate::tree::Repo {
            id: "r".into(),
            path: cwd.clone(),
            github: None,
        }];
        let mut info = info("a", None, false);
        info.cwd = cwd.clone();
        d.chats.lock().unwrap().insert(
            "a".into(),
            Chat {
                info,
                name_request: None,
                log: vec![],
                live: broadcast::channel(1).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            },
        );
        let (out, mut rx) = mpsc::unbounded_channel();
        for path in [PathBuf::from("agent output.txt"), file] {
            let request = serde_json::from_value(serde_json::json!({
                "type": "read_file", "chat": "a", "id": "request", "path": path,
            }))
            .unwrap();
            assert!(handle(&d, &owner(), request, &out).is_none());
            let reply = rx.recv().await.unwrap();
            assert_eq!(
                serde_json::to_value(reply).unwrap(),
                serde_json::json!({
                    "type": "file_preview", "id": "request",
                    "result": { "Ok": { "name": "agent output.txt", "data": "aGVsbG8K" } },
                }),
            );
        }
        let missing = ClientMsg::ReadFile {
            chat: "a".into(),
            id: "missing".into(),
            path: "missing.txt".into(),
        };
        assert!(handle(&d, &owner(), missing, &out).is_none());
        assert!(
            matches!(rx.recv().await, Some(ServerMsg::FilePreview { id, result: Err(error) })
            if id == "missing" && error.starts_with("cannot read file:"))
        );
        let outside = temp("preview-outside");
        std::fs::write(&outside, b"secret").unwrap();
        let request = ClientMsg::ReadFile {
            chat: "a".into(),
            id: "outside".into(),
            path: outside.clone(),
        };
        assert!(handle(&d, &owner(), request, &out).is_none());
        assert!(
            matches!(rx.recv().await, Some(ServerMsg::FilePreview { result: Err(error), .. })
            if error.starts_with("only files in project folders"))
        );
        let text = attach(
            &d,
            "a",
            String::new(),
            vec![Upload {
                name: "drop.txt".into(),
                data: "aGVsbG8K".into(),
            }],
        )
        .unwrap();
        let dropped = PathBuf::from(text.rsplit_once("- ").unwrap().1);
        let request = ClientMsg::ReadFile {
            chat: "a".into(),
            id: "dropped".into(),
            path: dropped,
        };
        assert!(handle(&d, &owner(), request, &out).is_none());
        assert!(matches!(
            rx.recv().await,
            Some(ServerMsg::FilePreview { result: Ok(_), .. })
        ));
        std::fs::remove_dir_all(attachments(&d, "a")).unwrap();
        std::fs::remove_file(outside).unwrap();
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn preview_accepts_only_regular_files_up_to_the_limit() {
        assert_eq!(
            preview_file(&std::env::temp_dir(), None).unwrap_err(),
            "only regular files can be previewed"
        );
        let path = temp("preview-size");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE_BYTES as u64).unwrap();
        let preview = preview_file(&path, None).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(preview.data)
            .unwrap();
        assert_eq!(bytes.len(), MAX_FILE_BYTES);
        file.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
        assert_eq!(
            preview_file(&path, None).unwrap_err(),
            "files over 10 MiB cannot be previewed"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn busy_means_an_unfinished_turn() {
        let user = Event::User {
            id: "u".into(),
            text: "hi".into(),
            from: None,
            attention: false,
            by: None,
        };
        let done = Event::TurnCompleted { usage: None };
        let stopped = Event::Stopped { error: None };
        let note = Event::Error {
            message: "x".into(),
        };
        assert!(!busy(&[]));
        assert!(busy(&[user.clone(), note.clone()]));
        assert!(!busy(&[user.clone(), done.clone(), note]));
        assert!(!busy(&[user.clone(), stopped]));
        assert!(busy(&[user.clone(), done, user]));
    }

    #[test]
    fn unresolved_approvals() {
        let asked = |id: &str| Event::ApprovalRequested {
            id: id.into(),
            tool: "Bash".into(),
            input: Value::Null,
        };
        let answered = Event::ApprovalResolved {
            id: "a".into(),
            allow: true,
        };
        assert_eq!(unresolved(&[asked("a"), asked("b"), answered]), ["b"]);
    }

    #[test]
    fn partial_last_line_is_truncated() {
        let path = temp("log");
        assert_eq!(load_log(&path), None);
        let done = Event::TurnCompleted { usage: None };
        append(&path, &done);
        let whole = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{whole}{{\"type\":\"te")).unwrap();
        assert_eq!(load_log(&path), Some(vec![done.clone()]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), whole);
        append(&path, &done); // lands on its own line
        assert_eq!(load_log(&path), Some(vec![done.clone(), done]));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn queue_round_trip() {
        let path = temp("queue");
        assert!(load_queue(&path).turns.is_empty());
        let turn = |id: &str| Turn {
            id: id.into(),
            text: "a\nb".into(),
            ..Default::default()
        };
        let queue = Queue {
            turns: vec![turn("1"), turn("2")],
            notes: vec!["n".into()],
            todos_unseen: true,
            roster: String::new(),
        };
        save_queue(&path, &queue);
        let back = load_queue(&path);
        assert_eq!(back.turns, queue.turns);
        assert_eq!(back.notes, queue.notes);
        assert!(back.todos_unseen);
        std::fs::remove_file(path).unwrap();
    }

    fn owner() -> Who {
        Who {
            name: "rick".into(),
            share: None,
            invite: None,
        }
    }

    #[tokio::test]
    async fn members_send_named_and_a_kick_drops_their_queue() {
        let tree: Tree = serde_json::from_value(serde_json::json!({
            "projects": [{"id": "p1", "name": "a", "repos": []}],
            "workspaces": [
                {"id": "w1", "project": "p1", "name": "main", "branch": null, "path": "/a"},
                {"id": "w2", "project": "p2", "name": "main", "branch": null, "path": "/b"}]
        }))
        .unwrap();
        let d = Daemon {
            chats: Default::default(),
            tree: Arc::new(Mutex::new(tree)),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(16).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        for (id, ws) in [("mp-shared", "w1"), ("mp-other", "w2")] {
            let chat = Chat {
                info: ChatInfo {
                    workspace: Some(ws.into()),
                    ..info(id, None, true)
                },
                name_request: None,
                log: vec![],
                live: broadcast::channel(8).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            };
            d.chats.lock().unwrap().insert(id.into(), chat);
        }
        let scope = Scope::Project("p1".into());
        add_member(&d, "Bob".into(), Role::Drive, scope.clone()).unwrap();
        add_member(&d, "Cy".into(), Role::Watch, scope.clone()).unwrap();
        assert!(add_member(&d, "bob".into(), Role::Watch, scope).is_err()); // taken
        let as_member = |name: &str| {
            let m = d
                .members
                .lock()
                .unwrap()
                .iter()
                .find(|m| m.member.name == name)
                .cloned();
            Who {
                name: name.into(),
                share: m.map(|m| m.member),
                invite: None,
            }
        };
        let (bob, cy) = (as_member("Bob"), as_member("Cy"));
        let send = |chat: &str, id: &str| -> ClientMsg {
            serde_json::from_value(serde_json::json!(
                {"type": "send", "chat": chat, "id": id, "text": "hi"}))
            .unwrap()
        };
        // Checked first: Cy watches, nobody but the owner sees the other project.
        assert!(check(&d, &cy, &send("mp-shared", "x")).is_err());
        assert_eq!(
            check(&d, &bob, &send("mp-other", "x")),
            Err("no chat mp-other".into())
        );
        assert!(check(&d, &bob, &ClientMsg::Shutdown).is_err());
        let ServerMsg::Chats {
            chats, me, members, ..
        } = list(&d, &bob)
        else {
            panic!()
        };
        assert_eq!(
            chats.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["mp-shared"]
        );
        assert_eq!(me.unwrap().name, "Bob");
        assert!(members.is_empty());

        let (out, _rx) = mpsc::unbounded_channel();
        assert!(check(&d, &bob, &send("mp-shared", "b1")).is_ok());
        assert!(handle(&d, &bob, send("mp-shared", "b1"), &out).is_none());
        assert!(handle(&d, &owner(), send("mp-shared", "r1"), &out).is_none());
        // Reusing someone's id is a no-op, not a takeover.
        assert!(handle(&d, &bob, send("mp-shared", "r1"), &out).is_none());
        {
            let chats = d.chats.lock().unwrap();
            let q = &chats["mp-shared"].queue;
            assert_eq!(q.turns.len(), 2);
            let prompt = q.turns[0].prompt();
            assert!(
                prompt.starts_with("[faden]: This chat is shared"),
                "{prompt}"
            );
            assert!(prompt.ends_with("[Bob]: hi"), "{prompt}");
            assert_eq!(q.turns[1].prompt(), "[rick]: hi"); // owner named, intro once
        }
        // Bob can't drop the owner's message.
        assert!(unqueue(&d, Some("Bob"), "mp-shared", "r1").is_err());

        set_member(&d, "Bob", None).unwrap();
        assert!(resolve(&d, &Principal::Member("gone".into())).is_none());
        let chats = d.chats.lock().unwrap();
        let ids: Vec<_> = chats["mp-shared"]
            .queue
            .turns
            .iter()
            .map(|t| t.id.clone())
            .collect();
        assert_eq!(ids, ["r1"]);
        drop(chats);
        let late = Turn {
            id: "b2".into(),
            by: Some("Bob".into()),
            ..Default::default()
        };
        assert!(enqueue(&d, "mp-shared", late).is_err()); // a frame in flight at the kick
        set_member(&d, "Cy", None).unwrap();
    }

    /// A daemon with two chats, `c1` and its sub-agent `sub`, and `c2`.
    fn guest_daemon() -> Daemon {
        let d = Daemon {
            chats: Default::default(),
            tree: Default::default(),
            token: Default::default(),
            settings: Default::default(),
            port: 0,
            changed: broadcast::channel(16).0,
            usage: Default::default(),
            pull_requests: Default::default(),
            members: Default::default(),
            invites: Default::default(),
            owner: Arc::new("rick".into()),
            present: Default::default(),
            typing: broadcast::channel(1).0,
        };
        for (id, parent) in [("c1", None), ("sub", Some("c1")), ("c2", None)] {
            let chat = Chat {
                info: info(id, parent, true),
                name_request: None,
                log: vec![],
                live: broadcast::channel(8).0,
                wake: Default::default(),
                gate: Gate::default(),
                queue: Queue::default(),
                approvals: HashMap::new(),
                token: String::new(),
            };
            d.chats.lock().unwrap().insert(id.into(), chat);
        }
        d
    }

    #[tokio::test]
    async fn invites_let_a_guest_sign_in_and_nothing_else() {
        let d = guest_daemon();
        assert!(create_invite(&d, "nope".into(), Role::Watch).is_err());
        let (chat, link) = create_invite(&d, "c1".into(), Role::Drive).unwrap();
        assert_eq!(chat, "c1");
        let secret = link.split(':').nth(4).unwrap().split('&').next().unwrap();
        assert!(
            secret.starts_with("inv_") && link.ends_with("&chat=rick/c1"),
            "{link}"
        );
        let id = d.invites.lock().unwrap()[0].id.clone();
        assert_eq!(
            d.invites.lock().unwrap()[0].secret_sha256,
            members::sha256_hex(secret)
        );

        let guest = resolve(&d, &Principal::Invite(id.clone())).unwrap();
        let send = serde_json::from_str::<ClientMsg>(
            r#"{"type":"send","chat":"c1","id":"x","text":"hi"}"#,
        )
        .unwrap();
        for msg in [ClientMsg::List, send, ClientMsg::Shutdown] {
            assert!(check(&d, &guest, &msg).is_err());
        }
        assert!(check(&d, &guest, &ClientMsg::Join).is_ok());
        // Nobody else may: the owner doesn't sign in.
        assert!(check(&d, &owner(), &ClientMsg::Join).is_err());
        let ServerMsg::Invite {
            chat_name, role, ..
        } = invite_offer(&d, &id)
        else {
            panic!()
        };
        assert_eq!((chat_name.as_str(), role), ("c1", Role::Drive));

        // Signed in as GitHub's `octocat`: a Chat member with the invite's role.
        let (name, token) = join_as(&d, &id, "octocat").unwrap();
        assert_eq!(name, "octocat");
        let (_, again) = join_as(&d, &id, "Octocat").unwrap();
        assert_ne!(token, again); // a new token on the same row
        assert_eq!(d.members.lock().unwrap().len(), 1);
        let row = d.members.lock().unwrap()[0].clone();
        assert_eq!(row.member.scope, Scope::Chat("c1".into()));
        assert_eq!(row.member.role, Role::Drive);
        assert_eq!(row.token_sha256, members::sha256_hex(&again));
        // Names the owner can't have, or already gave to a project share, are refused.
        assert!(join_as(&d, &id, "rick").is_err());
        assert!(join_as(&d, &id, "faden").is_err());
        assert!(join_as(&d, &id, &"x".repeat(33)).is_err());
        add_member_unchecked(&d, "Bob", Scope::Project("p".into()));
        assert!(join_as(&d, &id, "bob").is_err());
        // Another chat's link adds a second row under the same name; kick takes both.
        let (_, link2) = create_invite(&d, "c2".into(), Role::Watch).unwrap();
        assert!(link2.contains("&chat=rick/c2"));
        let id2 = d.invites.lock().unwrap()[1].id.clone();
        join_as(&d, &id2, "octocat").unwrap();
        let rows = |n: &str| {
            (d.members.lock().unwrap().iter())
                .filter(|m| m.member.name == n)
                .count()
        };
        assert_eq!(rows("octocat"), 2);
        set_member(&d, "octocat", Some(Role::Watch)).unwrap();
        assert!(
            d.members
                .lock()
                .unwrap()
                .iter()
                .all(|m| m.member.role == Role::Watch)
        );
        let m = d.members.lock().unwrap()[0].clone();
        let cat = resolve(&d, &Principal::Member(m.id)).unwrap();
        assert_eq!(access(&d, &cat, "sub"), Access::Role(Role::Watch));
        assert_eq!(access(&d, &cat, "c2"), Access::None);
        set_member(&d, "octocat", None).unwrap();
        assert_eq!(rows("octocat"), 0);

        // Revoked or expired: the principal is gone, and no sign-in completes.
        let revoke = ClientMsg::RevokeInvite { chat: "c1".into() };
        let (out, _rx) = mpsc::unbounded_channel();
        handle(&d, &owner(), revoke, &out);
        assert!(resolve(&d, &Principal::Invite(id.clone())).is_none());
        assert!(join_as(&d, &id, "octocat").is_err());
        d.invites.lock().unwrap()[0].expires = invite::now() - 1;
        assert!(resolve(&d, &Principal::Invite(id2.clone())).is_none());
        assert!(join_as(&d, &id2, "octocat").is_err());
    }

    /// A share the owner made by hand (no chat check).
    fn add_member_unchecked(d: &Daemon, name: &str, scope: Scope) {
        d.members.lock().unwrap().push(Stored {
            id: format!("m-{name}"),
            member: Member {
                name: name.into(),
                role: Role::Watch,
                scope,
            },
            token_sha256: String::new(),
        });
    }

    #[test]
    fn gate_checks_token_and_origin() {
        let members = [("m-1".to_string(), members::sha256_hex("b0b"))];
        let invites = [("i-1".to_string(), members::sha256_hex("inv_abc"))];
        let ok = |q, p, o| {
            let allowed = ["https://box.ts.net".into()];
            gate("t0k", &members, &invites, q, p, o, &allowed)
        };
        let owner = Ok(Principal::Owner);
        assert_eq!(ok(None, Some("faden, t0k"), None), owner);
        assert_eq!(ok(Some("t0k"), None, None), owner); // old clients
        assert_eq!(
            ok(None, Some("faden, b0b"), None),
            Ok(Principal::Member("m-1".into()))
        );
        assert_eq!(ok(None, Some("faden"), None), Err(StatusCode::UNAUTHORIZED));
        assert_eq!(ok(None, None, None), Err(StatusCode::UNAUTHORIZED));
        assert_eq!(
            ok(Some("nope"), Some("faden, t0"), None),
            Err(StatusCode::UNAUTHORIZED)
        );
        let p = Some("faden,t0k");
        assert_eq!(ok(None, p, Some("http://localhost:3000")), owner);
        assert_eq!(ok(None, p, Some("https://box.ts.net")), owner);
        assert_eq!(
            ok(None, p, Some("https://evil.example")),
            Err(StatusCode::FORBIDDEN)
        );
        let suffix = Some("https://box.ts.net.evil.example");
        assert_eq!(ok(None, p, suffix), Err(StatusCode::FORBIDDEN));
        // `inv_` secrets match invites only, and invites only match `inv_` secrets.
        assert_eq!(
            ok(None, Some("faden, inv_abc"), None),
            Ok(Principal::Invite("i-1".into()))
        );
        assert_eq!(
            ok(None, Some("faden, inv_nope"), None),
            Err(StatusCode::UNAUTHORIZED)
        );
        let as_member = [("m-2".to_string(), members::sha256_hex("inv_abc"))];
        let tok = gate(
            "t0k",
            &as_member,
            &[],
            None,
            Some("faden, inv_abc"),
            None,
            &[],
        );
        assert_eq!(tok, Err(StatusCode::UNAUTHORIZED));
        let swapped = gate("t0k", &[], &invites, None, Some("faden, abc"), None, &[]);
        assert_eq!(swapped, Err(StatusCode::UNAUTHORIZED));
        // A member's token is refused cross-site too.
        let b = Some("faden, b0b");
        assert_eq!(
            ok(None, b, Some("https://evil.example")),
            Err(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn sweep_stops_only_this_ports_harnesses() {
        let fake = |port: u16| {
            let config = format!("/home/x/.faden/{port}/mcp/abc.json");
            std::process::Command::new("sh")
                .args(["-c", "read _", "claude", "--mcp-config", &config])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let (mut ours, mut other) = (fake(1), fake(2));
        sweep(1);
        assert!(!ours.wait().unwrap().success());
        assert!(other.try_wait().unwrap().is_none());
        other.kill().unwrap();
        other.wait().unwrap();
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
    fn repo_defaults_to_the_parents() {
        let parent = PathBuf::from("/parent");
        assert_eq!(repo_dir(None, parent.clone()), Ok(parent.clone()));
        assert_eq!(repo_dir(Some("/"), parent.clone()), Ok("/".into()));
        for bad in ["", "src", "/no/such/dir"] {
            assert!(repo_dir(Some(bad), parent.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn codex_spawns_no_claude() {
        let mut codex = info("x", None, true);
        codex.harness = Harness::Codex;
        let chats = HashMap::from([("x", &codex)]);
        let s = Settings::default();
        assert!(check_spawn(&chats, "x", Harness::Claude, &s).is_err());
        assert_eq!(check_spawn(&chats, "x", Harness::Codex, &s), Ok(()));
    }

    #[test]
    fn token_compare() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
        assert!(!same("", "a"));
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
