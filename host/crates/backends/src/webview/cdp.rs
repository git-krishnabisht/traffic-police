//! The DevTools protocol over one WebSocket ([`crate::ws`]): commands to the browser and, with the
//! id of a session, to each of its pages and workers; their answers, and the events between them.

use std::time::Duration;

use serde_json::{Value, json};
use traffic_police_adb::{Adb, Device};

use crate::ws::{self, Connected, WebSocket};

/// How long the app has to answer the handshake, and to say what it is.
const OPEN: Duration = Duration::from_secs(5);

pub(super) struct Cdp {
    ws: WebSocket,
    last_id: u64,
    /// The WebView's version: `151.0.7922.199`. Empty where it does not say it: WebView 58 does
    /// not know the question.
    pub version: String,
}

/// What the browser sent.
#[derive(Debug)]
pub(super) enum Message {
    /// Something happened in a session (`""`: in the browser itself).
    Event { session: String, method: String, params: Value },
    /// The answer to the command with this number ([`Cdp::send`]).
    Reply(u64, Result<Value, String>),
}

impl Cdp {
    /// Connects to the process's DevTools socket, straight through adb: no forward that a killed
    /// traffic-police would leave behind. The version comes before anything else is asked.
    pub async fn open(adb: &Adb, device: &Device, socket: &str) -> Result<Cdp, String> {
        let open = async {
            let stream = adb.open_service(device.transport_id, &format!("localabstract:{socket}")).await;
            // (DevTools takes a Host that is an address or `localhost`, and no Origin)
            let stream = stream.map_err(|e| e.to_string())?;
            let mut cdp = match ws::connect(stream, "localhost", "/devtools/browser").await {
                Ok(Connected::Open(ws)) => Cdp { ws, last_id: 0, version: String::new() },
                Ok(Connected::Redirect(to)) => return Err(format!("redirected to {to}")),
                Err(e) => return Err(e.to_string()),
            };
            let asked = cdp.send("", "Browser.getVersion", json!({})).await?;
            cdp.version = loop {
                if let Message::Reply(id, answer) = cdp.recv().await?
                    && id == asked
                {
                    // `Chrome/151.0.7922.199`
                    let answer = answer.unwrap_or_default();
                    let product = answer["product"].as_str().unwrap_or_default();
                    break product.rsplit('/').next().unwrap_or_default().to_string();
                }
            };
            Ok(cdp)
        };
        tokio::time::timeout(OPEN, open).await.unwrap_or_else(|_| Err("no answer in 5 s".into()))
    }

    /// Sends a command, without waiting: its answer comes from [`Cdp::recv`], with this number.
    pub async fn send(&mut self, session: &str, method: &str, params: Value) -> Result<u64, String> {
        self.last_id += 1;
        let mut m = json!({ "id": self.last_id, "method": method, "params": params });
        if !session.is_empty() {
            m["sessionId"] = json!(session);
        }
        self.ws.send_text(&m.to_string()).await.map_err(|e| e.to_string())?;
        Ok(self.last_id)
    }

    /// The next message; an error once the connection ended. Cancel-safe.
    pub async fn recv(&mut self) -> Result<Message, String> {
        loop {
            let text = self.ws.recv_text().await.map_err(|e| e.to_string())?;
            let text = text.ok_or("the app closed the connection")?;
            let Ok(Value::Object(mut m)) = serde_json::from_str(&text) else { continue };
            let mut take = |k: &str| m.remove(k).unwrap_or(Value::Null);
            if let Value::String(method) = take("method") {
                let session = take("sessionId").as_str().unwrap_or_default().to_string();
                return Ok(Message::Event { session, method, params: take("params") });
            }
            if let Some(id) = take("id").as_u64() {
                return Ok(Message::Reply(
                    id,
                    match take("error") {
                        Value::Null => Ok(take("result")),
                        e => Err(e["message"].as_str().unwrap_or("error").to_string()),
                    },
                ));
            }
        }
    }

    pub async fn close(mut self) {
        self.ws.close().await;
    }
}
