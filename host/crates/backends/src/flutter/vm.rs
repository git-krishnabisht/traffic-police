//! The Dart VM service's JSON-RPC 2.0 over [`crate::ws`]: calls with string ids, their replies in
//! whatever order they come (an isolate paused in a debugger answers when it runs again, the
//! others at once), and the `streamNotify` events between them.
//!
//! A message is first read for what it is (its method, id and error, the rest skipped), and only
//! a reply somebody waits for is read whole, by that caller's reader: a reply can hold a body of
//! tens of megabytes as an array of numbers, which as JSON values (with `preserve_order`, about
//! 80 bytes each) would take gigabytes.

use std::collections::VecDeque;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpStream;

use crate::ws::{self, Connected, Moved, WebSocket};

/// Why a call did not return a result.
#[derive(Debug)]
pub enum RpcError {
    /// The VM service closed the connection (the app exited, or DDS took over).
    Closed,
    Timeout,
    /// The JSON-RPC error object: code, message, details.
    Rpc(i64, String, Option<String>),
    Io(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Closed => write!(f, "the VM service closed the connection"),
            RpcError::Timeout => write!(f, "the VM service did not answer in time"),
            RpcError::Rpc(code, m, Some(d)) => write!(f, "{m} ({code}): {d}"),
            RpcError::Rpc(code, m, None) => write!(f, "{m} ({code})"),
            RpcError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// What a message is: an event, or the reply to a call (what it holds is not read).
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

/// A reply's result, read as `T`.
#[derive(Deserialize)]
struct Outcome<T> {
    #[serde(default = "Option::default")]
    result: Option<T>,
}

/// What the VM service sent.
#[derive(Debug)]
pub enum Message {
    /// A `streamNotify`.
    Event(Value),
    /// The reply to the call with this number ([`Vm::send`]).
    Reply(u64, Reply),
}

/// A reply, not read yet: the whole message, `{"jsonrpc", "id", "result"}` or an error.
#[derive(Debug)]
pub struct Reply {
    text: String,
    error: Option<Value>,
}

impl Reply {
    /// Its result as JSON.
    pub fn json(&self) -> Result<Value, RpcError> {
        self.read(|text| serde_json::from_str::<Outcome<Value>>(text).map(|r| r.result.unwrap_or(Value::Null)))
    }

    /// Its result, from the whole message, with `read`.
    pub fn read<T>(&self, read: impl FnOnce(&str) -> serde_json::Result<T>) -> Result<T, RpcError> {
        if let Some(e) = &self.error {
            return Err(RpcError::Rpc(
                e["code"].as_i64().unwrap_or(0),
                e["message"].as_str().unwrap_or("error").to_string(),
                e["data"]["details"].as_str().map(str::to_string),
            ));
        }
        // JSON-RPC's code for a reply that does not parse
        read(&self.text).map_err(|e| RpcError::Rpc(-32700, format!("the reply did not read: {e}"), None))
    }
}

/// One connection to the VM service (or to DDS in front of it).
pub struct Vm {
    ws: WebSocket,
    last_id: u64,
    /// What came while [`Vm::call`] waited for its reply.
    queue: VecDeque<Message>,
}

/// Where a connection attempt went.
pub enum Open {
    Vm(Vm),
    /// DDS serves this VM: its address on the host.
    Redirect(String),
}

/// `http://127.0.0.1:43217/Wq9tyH3o9fo=/` (or ws://) as host, port and the WebSocket path.
pub fn ws_target(uri: &str) -> Option<(String, u16, String)> {
    let rest = uri.split_once("://").map_or(uri, |(_, r)| r);
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, p) = v6.split_once("]:")?;
        (h.to_string(), p)
    } else {
        let (h, p) = authority.rsplit_once(':')?;
        (h.to_string(), p)
    };
    let port: u16 = port.parse().ok()?;
    // the auth code's segment, without a `ws` that is there already
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.last() == Some(&"ws") {
        segments.pop();
    }
    let prefix: String = segments.iter().map(|s| format!("/{s}")).collect();
    Some((host, port, format!("{prefix}/ws")))
}

impl Vm {
    /// Opens the VM service that `stream` reaches, with its auth-code path (`/<token>/ws`).
    pub async fn open(stream: TcpStream, authority: &str, path: &str) -> Result<Open, RpcError> {
        let attempt = tokio::time::timeout(Duration::from_secs(5), ws::connect(stream, authority, path)).await;
        match attempt {
            Err(_) => Err(RpcError::Timeout),
            Ok(Err(e)) => Err(RpcError::Io(e.to_string())),
            Ok(Ok(Connected::Redirect(l))) => Ok(Open::Redirect(l)),
            Ok(Ok(Connected::Open(ws))) => Ok(Open::Vm(Vm { ws, last_id: 0, queue: VecDeque::new() })),
        }
    }

    /// Calls `method` without waiting: its reply comes from [`Vm::recv`], with the number
    /// returned here. A call for a paused isolate is answered once the isolate runs again.
    pub async fn send(&mut self, method: &str, params: Value) -> Result<u64, RpcError> {
        self.last_id += 1;
        let request =
            json!({ "jsonrpc": "2.0", "id": format!("tp{}", self.last_id), "method": method, "params": params });
        self.ws.send_text(&request.to_string()).await.map_err(|e| RpcError::Io(e.to_string()))?;
        Ok(self.last_id)
    }

    /// The next message; `Err(Closed)` when the connection ended. Cancel-safe.
    pub async fn recv(&mut self) -> Result<Message, RpcError> {
        match self.queue.pop_front() {
            Some(m) => Ok(m),
            None => self.read().await,
        }
    }

    async fn read(&mut self) -> Result<Message, RpcError> {
        loop {
            let text = match self.ws.recv_text().await {
                Err(e) => return Err(RpcError::Io(e.to_string())),
                Ok(None) => return Err(RpcError::Closed),
                Ok(Some(t)) => t,
            };
            let Ok(m) = serde_json::from_str::<Envelope>(&text) else { continue };
            if m.method.as_deref() == Some("streamNotify") {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    return Ok(Message::Event(v));
                }
            } else if let Some(id) =
                m.id.as_ref().and_then(Value::as_str).and_then(|i| i.strip_prefix("tp")?.parse().ok())
            {
                return Ok(Message::Reply(id, Reply { text, error: m.error }));
            }
        }
    }

    /// Calls `method` and waits for its result; what else arrives meanwhile is kept.
    pub async fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        let id = self.send(method, params).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, self.read()).await {
                Err(_) => return Err(RpcError::Timeout),
                Ok(Err(e)) => return Err(e),
                Ok(Ok(Message::Reply(i, reply))) if i == id => return reply.json(),
                Ok(Ok(m)) => self.queue.push_back(m),
            }
        }
    }

    /// What went over the connection since the last call ([`WebSocket::take_moved`]).
    pub fn take_moved(&mut self) -> Option<Moved> {
        self.ws.take_moved()
    }

    pub async fn close(mut self) {
        self.ws.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_uris_become_websocket_targets() {
        assert_eq!(
            ws_target("http://127.0.0.1:43217/Wq9tyH3o9fo=/"),
            Some(("127.0.0.1".into(), 43217, "/Wq9tyH3o9fo=/ws".into()))
        );
        assert_eq!(ws_target("http://127.0.0.1:43217/"), Some(("127.0.0.1".into(), 43217, "/ws".into())));
        assert_eq!(ws_target("ws://127.0.0.1:61234/QwE=/ws"), Some(("127.0.0.1".into(), 61234, "/QwE=/ws".into())));
        assert_eq!(ws_target("http://[::1]:8181/abc=/"), Some(("::1".into(), 8181, "/abc=/ws".into())));
        assert_eq!(ws_target("http://127.0.0.1:1/abcws=/"), Some(("127.0.0.1".into(), 1, "/abcws=/ws".into())));
        assert_eq!(ws_target("http://127.0.0.1/x/"), None);
    }
}
