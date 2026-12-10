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
use axum::routing::get;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

pub const PORT: u16 = 7777;

struct Chat {
    info: ChatInfo,
    /// Every event, in order; an event's `seq` is its index + 1.
    // ponytail: in memory, lost when the daemon restarts; persist under ~/.faden with chat restore.
    log: Vec<Event>,
    /// Live fan-out to subscribers, as `(seq, event)`.
    live: broadcast::Sender<(u64, Event)>,
    /// Messages waiting for their turn; the runner takes them one at a time.
    inbox: mpsc::Sender<Turn>,
}

#[derive(Clone)]
struct Daemon {
    chats: Arc<Mutex<HashMap<String, Chat>>>,
    token: Arc<String>,
    settings: Arc<Settings>,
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

pub async fn serve(port: u16) -> anyhow::Result<()> {
    let daemon = Daemon {
        chats: Default::default(),
        token: Arc::new(load_or_create_token()?),
        settings: Arc::new(load_settings()?),
    };
    let app = Router::new().route("/", get(upgrade)).with_state(daemon);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| {
            format!("cannot listen on 127.0.0.1:{port}: is another daemon running?")
        })?;
    eprintln!("faden: listening on ws://127.0.0.1:{port}");
    axum::serve(listener, app).await?;
    Ok(())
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
            session,
            model,
            permission_mode,
            cwd,
            parent,
        } => Some(
            match create(d, harness, session, model, permission_mode, cwd, parent) {
                Ok(chat) => ServerMsg::Created { chat },
                Err(message) => error(message),
            },
        ),
        ClientMsg::List => {
            let chats = d
                .chats
                .lock()
                .unwrap()
                .values()
                .map(|c| c.info.clone())
                .collect();
            Some(ServerMsg::Chats { chats })
        }
        ClientMsg::Subscribe { chat, after_seq } => {
            // Backlog and live receiver are taken under one lock, so no event falls between them.
            let chats = d.chats.lock().unwrap();
            let Some(c) = chats.get(&chat) else {
                return Some(error(format!("no chat {chat}")));
            };
            let after = after_seq.unwrap_or(c.log.len() as u64);
            let backlog: Vec<Event> = c.log.iter().skip(after as usize).cloned().collect();
            let live = c.live.subscribe();
            drop(chats);
            tokio::spawn(forward(d.clone(), chat, after, backlog, live, out.clone()));
            None
        }
        ClientMsg::Send { chat, id, text } => {
            let inbox = d.chats.lock().unwrap().get(&chat).map(|c| c.inbox.clone());
            let Some(inbox) = inbox else {
                return Some(error(format!("no chat {chat}")));
            };
            match inbox.try_send(Turn { id, text }) {
                Ok(()) => None,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    Some(error("queue full (32 messages)".into()))
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    Some(error(format!("chat {chat} is not running")))
                }
            }
        }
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

fn create(
    d: &Daemon,
    harness: Harness,
    session: Option<String>,
    model: Option<String>,
    permission_mode: String,
    cwd: PathBuf,
    parent: Option<String>,
) -> Result<ChatInfo, String> {
    let id = random_hex(4);
    let info = ChatInfo {
        id: id.clone(),
        harness,
        session: session.clone(),
        model: model.clone(),
        permission_mode: permission_mode.clone(),
        cwd: cwd.clone(),
        parent: parent.clone(),
        running: true,
    };
    // A resumed chat starts with the session's past turns.
    // ponytail: Claude only; Codex rollouts (~/.codex/sessions) are not imported yet.
    let log = match (harness, &session) {
        (Harness::Claude, Some(s)) => claude::history(s).unwrap_or_else(|e| {
            vec![Event::Error {
                message: format!("history not loaded: {e:#}"),
            }]
        }),
        _ => vec![],
    };
    let (inbox, inbox_rx) = mpsc::channel(32);
    let (live, _) = broadcast::channel(256);
    let chat = Chat {
        info: info.clone(),
        log,
        live,
        inbox,
    };
    {
        // Check and insert under one lock, so two spawns at once can't both pass the limit.
        let mut chats = d.chats.lock().unwrap();
        if let Some(p) = &parent {
            let infos: HashMap<&str, &ChatInfo> =
                chats.iter().map(|(k, c)| (k.as_str(), &c.info)).collect();
            check_spawn(&infos, p, &d.settings)?;
        }
        chats.insert(id.clone(), chat);
    }

    let d = d.clone();
    tokio::spawn(async move {
        let emit = |ev| record(&d, &id, ev);
        let res = match harness {
            Harness::Claude => {
                claude::run(session, model, permission_mode, cwd, inbox_rx, emit).await
            }
            Harness::Codex => codex::run(session, model, cwd, inbox_rx, emit).await,
        };
        // ponytail: a dead harness stays dead; restart with resume comes with persistence.
        let error = res.err().map(|e| format!("{e:#}"));
        record(&d, &id, Event::Stopped { error });
    });
    Ok(info)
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
        Event::SessionStarted { session_id } => c.info.session = Some(session_id.clone()),
        Event::Stopped { .. } => c.info.running = false,
        _ => {}
    }
    c.log.push(event.clone());
    let _ = c.live.send((c.log.len() as u64, event)); // Err = nobody subscribed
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
            harness: Harness::Claude,
            session: None,
            model: None,
            permission_mode: "auto".into(),
            cwd: "/".into(),
            parent: parent.map(Into::into),
            running,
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

    #[test]
    fn only_local_origins_pass() {
        assert!(is_local_origin("http://localhost:5173"));
        assert!(is_local_origin("http://127.0.0.1:7777"));
        assert!(!is_local_origin("https://evil.example"));
        assert!(!is_local_origin("http://localhost.evil.example"));
        assert!(!is_local_origin("null"));
    }
}
