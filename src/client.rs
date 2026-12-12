//! CLI commands that talk to the daemon. Each is a short WebSocket conversation.

use crate::daemon::{PROTOCOL, random_hex, token_path};
use crate::event::{Event, TodoOp};
use crate::members::{Role, Scope};
use crate::proto::{ChatStatus, ClientMsg, Harness, ServerMsg};
use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use std::fmt::Display;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

struct Conn(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Conn {
    /// `legacy` sends the token in the URL, the only way a daemon older than the subprotocol
    /// understands; `serve --replace` needs it to stop one.
    async fn open(port: u16, legacy: bool) -> anyhow::Result<Self> {
        let token = std::fs::read_to_string(token_path())
            .context("no daemon token: start the daemon with `faden serve`")?;
        let token = token.trim();
        let mut req = match legacy {
            true => format!("ws://127.0.0.1:{port}/?token={token}"),
            false => format!("ws://127.0.0.1:{port}/"),
        }
        .into_client_request()?;
        if !legacy {
            let protocols = format!("{PROTOCOL}, {token}").parse()?;
            req.headers_mut()
                .insert("sec-websocket-protocol", protocols);
        }
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .context("cannot reach the daemon: is `faden serve` running?")?;
        Ok(Self(ws))
    }

    async fn send(&mut self, msg: ClientMsg) -> anyhow::Result<()> {
        self.0
            .send(Message::Text(serde_json::to_string(&msg)?.into()))
            .await?;
        Ok(())
    }

    /// Next reply; a daemon `Error` becomes a Rust error.
    async fn recv(&mut self) -> anyhow::Result<ServerMsg> {
        loop {
            match self.0.next().await {
                Some(Ok(Message::Text(text))) => {
                    return match serde_json::from_str(&text)? {
                        ServerMsg::Error { message } => bail!(message),
                        msg => Ok(msg),
                    };
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e.into()),
                None => bail!("the daemon closed the connection"),
            }
        }
    }
}

/// `println!`, except a closed pipe (`faden watch … | head`) ends the process quietly.
/// The token rides in the `#` fragment, which the browser never sends to the server.
pub fn open(port: u16) -> anyhow::Result<()> {
    let token = std::fs::read_to_string(token_path())
        .context("no daemon token: start the daemon with `faden serve`")?;
    let url = format!("http://localhost:3000/#port={port}&token={}", token.trim());
    // ponytail: macOS `open` only, like the rest of the install path
    let ok = std::process::Command::new("open")
        .arg(url)
        .status()?
        .success();
    anyhow::ensure!(ok, "`open` failed");
    Ok(())
}

fn out(line: impl Display) {
    if let Err(e) = writeln!(std::io::stdout(), "{line}") {
        if e.kind() == ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("faden: cannot write output: {e}");
        std::process::exit(1);
    }
}

fn print(seq: u64, event: &Event) {
    let json = serde_json::to_string(event).expect("serialize");
    out(format_args!("{seq}\t{json}"));
}

#[allow(clippy::too_many_arguments)]
pub async fn new(
    port: u16,
    harness: Harness,
    name: String,
    session: Option<String>,
    model: Option<String>,
    permission_mode: String,
    cwd: PathBuf,
    parent: Option<String>,
    watch: bool,
) -> anyhow::Result<()> {
    // The daemon runs elsewhere, so a relative path must be resolved here.
    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("no such directory {}", cwd.display()))?;
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::Create {
        harness,
        name,
        session,
        model,
        permission_mode,
        cwd,
        workspace: None,
        parent,
        watch,
    })
    .await?;
    match conn.recv().await? {
        ServerMsg::Created { chat } => out(chat.id),
        other => bail!("unexpected reply: {other:?}"),
    }
    Ok(())
}

/// Ask the running daemon to exit.
pub async fn shutdown(port: u16) -> anyhow::Result<()> {
    Conn::open(port, true)
        .await?
        .send(ClientMsg::Shutdown)
        .await
}

/// Archive an idle chat.
pub async fn rm(port: u16, chat: String, force: bool) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::Archive { chat, force }).await?;
    match conn.recv().await? {
        ServerMsg::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

/// Make a sub-agent top-level.
pub async fn detach(port: u16, chat: String) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::Detach { chat }).await?;
    match conn.recv().await? {
        ServerMsg::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

pub async fn rename(port: u16, chat: String, name: String) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::Rename { chat, name }).await?;
    match conn.recv().await? {
        ServerMsg::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

pub async fn set_status(port: u16, chat: String, status: Option<ChatStatus>) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::SetStatus { chat, status }).await?;
    loop {
        match conn.recv().await? {
            ServerMsg::StatusSet { .. } => return Ok(()),
            ServerMsg::Chats { .. } => continue,
            other => bail!("unexpected reply: {other:?}"),
        }
    }
}

/// Try a chat's workspace on its project's main checkout, or with `undo` put main back.
pub async fn try_on_main(port: u16, chat: String, undo: bool) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::List).await?;
    let ServerMsg::Chats { chats, tree, .. } = conn.recv().await? else {
        bail!("unexpected reply");
    };
    let ws = chats
        .iter()
        .find(|c| c.id == chat)
        .and_then(|c| c.workspace.as_deref())
        .and_then(|w| tree.workspace(w))
        .with_context(|| format!("chat {chat} has no workspace"))?;
    let target = if undo {
        tree.main_of(&ws.project).context("project has no main")?
    } else {
        ws
    };
    conn.send(ClientMsg::Try {
        workspace: target.id.clone(),
    })
    .await?;
    match conn.recv().await? {
        ServerMsg::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

/// Edit a chat's todo list as a human, then print the list.
pub async fn todo(port: u16, chat: String, op: TodoOp) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::EditTodo {
        chat: chat.clone(),
        op,
    })
    .await?;
    // No reply when it worked; an error would come before this one.
    conn.send(ClientMsg::List).await?;
    let ServerMsg::Chats { chats, .. } = conn.recv().await? else {
        bail!("unexpected reply");
    };
    let c = chats.into_iter().find(|c| c.id == chat);
    out(serde_json::to_string(&c.map(|c| c.todos))?);
    Ok(())
}

pub async fn ls(port: u16) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::List).await?;
    match conn.recv().await? {
        ServerMsg::Chats { chats, .. } => {
            for c in chats {
                out(serde_json::to_string(&c)?);
            }
        }
        other => bail!("unexpected reply: {other:?}"),
    }
    Ok(())
}

/// The latest rate-limit usage, one JSON line per harness.
pub async fn usage(port: u16) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::List).await?;
    match conn.recv().await? {
        ServerMsg::Chats { usage, .. } => {
            for u in usage {
                out(serde_json::to_string(&u)?);
            }
        }
        other => bail!("unexpected reply: {other:?}"),
    }
    Ok(())
}

/// Add a repo and print its project's id.
pub async fn repo_add(port: u16, path: PathBuf) -> anyhow::Result<()> {
    let path = path
        .canonicalize()
        .with_context(|| format!("no such directory {}", path.display()))?;
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::AddRepo { path: path.clone() }).await?;
    match conn.recv().await? {
        ServerMsg::Chats { tree, .. } => {
            let repo = tree.repos.iter().find(|r| path.starts_with(&r.path));
            let project = repo.and_then(|r| tree.projects.iter().find(|p| p.repos.contains(&r.id)));
            match project {
                Some(p) => out(format_args!("{}\t{}", p.id, p.name)),
                None => bail!("repo not listed after adding it"),
            }
        }
        other => bail!("unexpected reply: {other:?}"),
    }
    Ok(())
}

/// Queue a message and print its turn. Returns true if the turn failed.
pub async fn send(port: u16, chat: String, text: String) -> anyhow::Result<bool> {
    let mut conn = Conn::open(port, false).await?;
    // Subscribe first (live only), so nothing of our turn can slip past.
    conn.send(ClientMsg::Subscribe {
        chat: chat.clone(),
        after_seq: None,
        tail: None,
    })
    .await?;
    let id = random_hex(8);
    conn.send(ClientMsg::Send {
        files: vec![],
        chat,
        id: id.clone(),
        text,
    })
    .await?;

    // Earlier queued turns may run first; ours starts at the User event carrying our id.
    let (mut ours, mut failed) = (false, false);
    loop {
        let ServerMsg::Event { seq, event, .. } = conn.recv().await? else {
            continue;
        };
        ours |= matches!(&event, Event::User { id: i, .. } if *i == id);
        if ours {
            print(seq, &event);
            failed |= matches!(event, Event::Error { .. });
        }
        match event {
            Event::TurnCompleted { .. } if ours => return Ok(failed),
            Event::Stopped { .. } => return Ok(true),
            _ => {}
        }
    }
}

/// Print a chat's events after `after`, then follow live until the chat stops.
pub async fn watch(port: u16, chat: String, after: u64) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::Subscribe {
        chat,
        after_seq: Some(after),
        tail: None,
    })
    .await?;
    loop {
        if let ServerMsg::Event { seq, event, .. } = conn.recv().await? {
            print(seq, &event);
            if let Event::Stopped { .. } = event {
                return Ok(());
            }
        }
    }
}

/// Share a project or workspace; prints the member's web UI link (their token, shown once).
pub async fn member_add(port: u16, name: String, role: Role, scope: Scope) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::AddMember { name, role, scope })
        .await?;
    loop {
        if let ServerMsg::MemberAdded { name, token, link } = conn.recv().await? {
            let machine = name.replace(' ', "-");
            out(link
                .unwrap_or_else(|| format!("http://localhost:3000/#d={machine}:{port}:{token}")));
            return Ok(());
        }
    }
}

/// Print every share, then the project and workspace ids to share.
pub async fn member_ls(port: u16) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::List).await?;
    let ServerMsg::Chats { members, tree, .. } = conn.recv().await? else {
        bail!("unexpected reply");
    };
    for m in members {
        out(serde_json::to_string(&m)?);
    }
    for p in tree.projects {
        out(format_args!("project\t{}\t{}", p.id, p.name));
    }
    for w in tree.workspaces {
        out(format_args!(
            "workspace\t{}\t{}\t{}",
            w.id,
            w.name,
            w.path.display()
        ));
    }
    Ok(())
}

/// Change a member's role, or kick them with `None`.
pub async fn member_set(port: u16, name: String, role: Option<Role>) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::SetMember { name, role }).await?;
    conn.recv().await.map(|_| ())
}
