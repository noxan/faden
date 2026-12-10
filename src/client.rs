//! CLI commands that talk to the daemon. Each is a short WebSocket conversation.

use crate::daemon::{PROTOCOL, random_hex, token_path};
use crate::event::Event;
use crate::proto::{ClientMsg, Harness, ServerMsg};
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
pub async fn rm(port: u16, chat: String) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::Archive { chat }).await?;
    match conn.recv().await? {
        ServerMsg::Error { message } => bail!(message),
        _ => Ok(()),
    }
}

pub async fn ls(port: u16) -> anyhow::Result<()> {
    let mut conn = Conn::open(port, false).await?;
    conn.send(ClientMsg::List).await?;
    match conn.recv().await? {
        ServerMsg::Chats { chats } => {
            for c in chats {
                out(serde_json::to_string(&c)?);
            }
        }
        other => bail!("unexpected reply: {other:?}"),
    }
    Ok(())
}

/// Claude Code sessions running in a terminal here, one JSON line each (pid, sessionId, cwd,
/// name, status), for `faden new claude --watch --session <sessionId> --cwd <cwd>`.
pub fn local() -> anyhow::Result<()> {
    let dir = std::env::home_dir()
        .context("no home dir")?
        .join(".claude/sessions");
    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))?
    {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(v) = std::fs::read(&path).map(|b| serde_json::from_slice::<serde_json::Value>(&b))
        else {
            continue;
        };
        let Ok(v) = v else { continue };
        // "cli" is a human's terminal; faden's own harnesses run as "sdk-cli".
        if v["entrypoint"] != "cli" {
            continue;
        }
        // A crashed process leaves its file behind.
        let alive = std::process::Command::new("kill")
            .args(["-0", &v["pid"].to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if alive {
            let keep = ["pid", "sessionId", "cwd", "name", "status"];
            let row: serde_json::Map<_, _> =
                keep.iter().map(|k| (k.to_string(), v[k].clone())).collect();
            out(serde_json::Value::Object(row));
        }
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
