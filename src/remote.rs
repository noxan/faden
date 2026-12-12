//! Reach a daemon from other machines over Iroh: E2E-encrypted QUIC, hole-punched where it can,
//! through a relay where it can't. The daemon keeps listening on 127.0.0.1 only; Iroh is a second
//! front door into the same WebSocket router (minus `/mcp`, which is for local harnesses).
//! Members may use it with their token; a drive member is not sandboxed (see README).
use anyhow::Context;
use axum::Router;
use axum::serve::Listener;
use iroh::endpoint::{QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::mpsc;

pub const ALPN: &[u8] = b"faden/0";

/// The listening endpoint, so `shutdown` can close it: peers then see the daemon go at once
/// instead of after their idle timeout.
static LISTENING: OnceLock<(tokio::runtime::Handle, Endpoint)> = OnceLock::new();

/// The relay when settings has none: n0's EU relay (`euc1-1`, as in iroh 1.6's defaults) without
/// the trailing dot of iroh's preset URLs, which WebKit rejects. One relay only: a browser dials
/// one URL, and relays don't forward between each other, so the daemon must be homed on it.
// ponytail: n0's public relay, "for development and testing"; ceiling is the self-hosted relay.
pub const DEFAULT_RELAY: &str = "https://euc1-1.relay.n0.iroh.link";

fn key_path(port: u16) -> PathBuf {
    crate::daemon::state_dir(port).join("iroh.key")
}

fn read_key(path: &PathBuf) -> Option<anyhow::Result<SecretKey>> {
    let bytes = std::fs::read(path).ok()?;
    Some(
        <[u8; 32]>::try_from(bytes)
            .map(|b| SecretKey::from_bytes(&b))
            .map_err(|_| anyhow::anyhow!("bad {}", path.display())),
    )
}

/// This daemon's endpoint id if it has a key; never creates one.
pub fn id(port: u16) -> Option<EndpointId> {
    Some(read_key(&key_path(port))?.ok()?.public())
}

/// The daemon's Iroh identity, one per port: two endpoints with the same key would fight over
/// the relay.
fn key(port: u16) -> anyhow::Result<SecretKey> {
    let path = key_path(port);
    if let Some(key) = read_key(&path) {
        return key;
    }
    let key = SecretKey::generate();
    std::fs::create_dir_all(path.parent().expect("has parent"))?;
    write_private(&path, &key.to_bytes())?;
    Ok(key)
}

fn write_private(path: &PathBuf, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    Ok(f.write_all(bytes)?)
}

/// Only the `relay` from settings (else `DEFAULT_RELAY`), no other n0 services: peers dial by
/// the id and relay in the ticket or link.
async fn bind(relay: Option<&str>, key: Option<SecretKey>) -> anyhow::Result<Endpoint> {
    // Keep-alive every 2 s, give up after 6 s: a dead peer shows in seconds, not the default ~30 s.
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(2))
        .max_idle_timeout(Some(Duration::from_secs(6).try_into()?))
        .build();
    let url = relay.unwrap_or(DEFAULT_RELAY);
    let url: RelayUrl = url.parse().with_context(|| format!("bad relay {url}"))?;
    let mut b = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::custom([url]))
        .transport_config(transport)
        .alpns(vec![ALPN.to_vec()]);
    if let Some(key) = key {
        b = b.secret_key(key);
    }
    Ok(b.bind().await?)
}

/// Serve `app` to Iroh peers. Runs beside the loopback listener; an error only loses remote reach.
pub fn listen(port: u16, relay: Option<String>, app: Router) {
    tokio::spawn(async move {
        let run = async {
            let ep = bind(relay.as_deref(), Some(key(port)?)).await?;
            let _ = LISTENING.set((tokio::runtime::Handle::current(), ep.clone()));
            eprintln!("faden: reachable over iroh as {} (faden ticket)", ep.id());
            // Serves before the endpoint is online (that takes ~3 s); peers dialing early retry.
            axum::serve(IrohListener::new(ep), app).await?;
            anyhow::Ok(())
        };
        if let Err(e) = run.await {
            eprintln!("faden: no iroh: {e:#}");
        }
    });
}

/// Close the Iroh endpoint, if any; from a non-runtime thread (see `daemon::shutdown`).
pub fn close() {
    if let Some((rt, ep)) = LISTENING.get() {
        let _ =
            rt.block_on(async { tokio::time::timeout(Duration::from_secs(1), ep.close()).await });
    }
}

/// One Iroh connection = one bi-stream = one HTTP/1 connection for axum.
// ponytail: Addr carries the peer's key for device pinning, unused until that lands.
struct IrohListener {
    ep: Endpoint,
    rx: mpsc::Receiver<(tokio::io::Join<RecvStream, SendStream>, EndpointId)>,
}

impl IrohListener {
    fn new(ep: Endpoint) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let accepting = ep.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                let tx = tx.clone();
                // Handshakes in parallel: one slow peer must not stall the others.
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let peer = conn.remote_id();
                    // The streams keep the connection open; dropping `conn` here is fine.
                    if let Ok((send, recv)) = conn.accept_bi().await {
                        let _ = tx.send((tokio::io::join(recv, send), peer)).await;
                    }
                });
            }
        });
        Self { ep, rx }
    }
}

impl Listener for IrohListener {
    type Io = tokio::io::Join<RecvStream, SendStream>;
    type Addr = EndpointId;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(io) => io,
            None => std::future::pending().await, // endpoint closed: the daemon is exiting
        }
    }

    fn local_addr(&self) -> std::io::Result<EndpointId> {
        Ok(self.ep.id())
    }
}

/// What a remote machine needs to dial this daemon: its id and relay. Not a secret; the token is.
pub fn ticket(port: u16, relay: Option<&str>) -> anyhow::Result<()> {
    let id = key(port)?.public();
    println!("{id} --relay {}", relay.unwrap_or(DEFAULT_RELAY));
    Ok(())
}

/// A member's link for the hosted web page, which dials over Iroh:
/// `#d=<name>:iroh:<endpoint id>:<token>:<relay, URI-encoded>`.
pub fn invite(name: &str, id: &str, token: &str, relay: Option<&str>) -> String {
    let machine = name.replace(' ', "-");
    let relay: String = (relay.unwrap_or(DEFAULT_RELAY).bytes())
        .map(|b| match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("{HOSTED_UI}#d={machine}:iroh:{id}:{token}:{relay}")
}

/// Where the hosted web page lives.
// ponytail: fixed to the project's GitHub Pages; make it a setting for a fork.
const HOSTED_UI: &str = "https://noxan.github.io/faden/";

/// Forward `127.0.0.1:<local>` to a remote daemon, so the web UI and CLI here use it as if it
/// were local: `faden connect <id> --local 7791`, then `#d=box:7791:<its token>`.
pub async fn connect(id: String, relay: Option<String>, local: u16) -> anyhow::Result<()> {
    let id: EndpointId = id.parse().context("bad endpoint id")?;
    let relay = Some(relay.unwrap_or_else(|| DEFAULT_RELAY.into()));
    let mut addr = EndpointAddr::new(id);
    if let Some(r) = &relay {
        addr = addr.with_relay_url(r.parse().with_context(|| format!("bad relay {r}"))?);
    }
    let ep = bind(relay.as_deref(), None).await?;
    let tcp = tokio::net::TcpListener::bind(("127.0.0.1", local)).await?;
    eprintln!("faden: 127.0.0.1:{local} → {}", id.fmt_short());
    loop {
        let (mut sock, _) = tcp.accept().await?;
        let (ep, addr) = (ep.clone(), addr.clone());
        tokio::spawn(async move {
            let streams = async {
                let conn = ep.connect(addr, ALPN).await?;
                anyhow::Ok(conn.open_bi().await?)
            };
            match streams.await {
                // Errors after this are the usual end of a connection: not worth a line.
                Ok((send, recv)) => {
                    let _ =
                        tokio::io::copy_bidirectional(&mut sock, &mut tokio::io::join(recv, send))
                            .await;
                }
                Err(e) => eprintln!("faden: connect: {e:#}"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_link_format() {
        assert_eq!(
            invite("Bob Lee", "abc123", "tok", None),
            "https://noxan.github.io/faden/#d=Bob-Lee:iroh:abc123:tok:https%3A%2F%2Feuc1-1.relay.n0.iroh.link"
        );
        assert!(
            invite("a", "i", "t", Some("https://r.example.com:8443/"))
                .ends_with(":https%3A%2F%2Fr.example.com%3A8443%2F")
        );
    }
}
