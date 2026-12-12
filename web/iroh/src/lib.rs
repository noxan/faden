//! A WebSocket client over an Iroh bi-stream, for the browser. The daemon serves its normal axum
//! router on that stream (see src/remote.rs), so this does a plain WebSocket handshake over it.
//! JS gets one function, `connect`, and a handle with `send` and `close`: no pending `&mut self`
//! calls, which wasm-bindgen forbids overlapping.
use futures_channel::mpsc;
use futures_util::{SinkExt, StreamExt};
use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http::HeaderValue};
use wasm_bindgen::prelude::*;

type Ws = tokio_tungstenite::WebSocketStream<tokio::io::Join<RecvStream, SendStream>>;

const ALPN: &[u8] = b"faden/0";

enum Out {
    Text(String),
    Close,
}

/// An open (or opening) connection. Dropping it closes it.
#[wasm_bindgen]
pub struct Conn {
    tx: mpsc::UnboundedSender<Out>,
}

#[wasm_bindgen]
impl Conn {
    pub fn send(&self, text: String) {
        let _ = self.tx.unbounded_send(Out::Text(text));
    }
    pub fn close(&self) {
        let _ = self.tx.unbounded_send(Out::Close);
    }
}

/// Bind an ephemeral endpoint, dial the daemon and upgrade a bi-stream to a WebSocket.
async fn dial(
    id: &str,
    relay: &str,
    protocols: &str,
) -> anyhow::Result<(Endpoint, Connection, Ws)> {
    let id: EndpointId = id.parse()?;
    let relay: RelayUrl = relay.parse()?;
    // Same liveness as the daemon: a dead peer shows in seconds.
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(2))
        .max_idle_timeout(Some(Duration::from_secs(6).try_into()?))
        .build();
    let ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::custom([relay.clone()]))
        .transport_config(transport)
        .bind()
        .await?;
    let conn = ep
        .connect(EndpointAddr::new(id).with_relay_url(relay), ALPN)
        .await?;
    let (send, recv) = conn.open_bi().await?;
    let mut req = "ws://faden/".into_client_request()?;
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", HeaderValue::from_str(protocols)?);
    let (ws, _) = tokio_tungstenite::client_async(req, tokio::io::join(recv, send)).await?;
    Ok((ep, conn, ws))
}

/// Dial `endpoint_id` through `relay_url` and run a WebSocket on a bi-stream. `protocols` is the
/// `Sec-WebSocket-Protocol` value, e.g. "faden, <token>". Calls `onopen()`, then `onmessage(text)`
/// per text frame, then `onclose(reason)` once, on failure or close.
#[wasm_bindgen]
pub fn connect(
    endpoint_id: String,
    relay_url: String,
    protocols: String,
    onopen: js_sys::Function,
    onmessage: js_sys::Function,
    onclose: js_sys::Function,
) -> Conn {
    let (tx, mut rx) = mpsc::unbounded();
    wasm_bindgen_futures::spawn_local(async move {
        let result = async {
            let (ep, conn, ws) = dial(&endpoint_id, &relay_url, &protocols).await?;
            let _ = onopen.call0(&JsValue::NULL);
            let (mut sink, mut stream) = ws.split();
            let reader = async {
                while let Some(m) = stream.next().await {
                    match m? {
                        Message::Text(t) => {
                            let _ = onmessage.call1(&JsValue::NULL, &JsValue::from_str(t.as_str()));
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                anyhow::Ok(())
            };
            let writer = async {
                while let Some(Out::Text(t)) = rx.next().await {
                    sink.send(Message::text(t)).await?;
                }
                let _ = sink.close().await; // Close, or the handle was dropped
                anyhow::Ok(())
            };
            // Either half ending ends the connection.
            futures_util::pin_mut!(reader, writer);
            futures_util::future::select(reader, writer)
                .await
                .factor_first()
                .0?;
            conn.close(0u32.into(), b"bye");
            ep.close().await;
            anyhow::Ok(())
        }
        .await;
        let reason = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
        let _ = onclose.call1(&JsValue::NULL, &JsValue::from_str(&reason));
    });
    Conn { tx }
}
