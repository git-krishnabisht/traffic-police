//! A minimal WebSocket client (RFC 6455), enough for the Dart VM service's JSON-RPC: text
//! messages (fragments joined), client frames masked, pings answered, a redirect reported
//! instead of followed (the VM service answers 302 when DDS owns it).

use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use bytes::{Buf, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

/// The most one message may hold. A body fetched from the VM service arrives as a JSON array of
/// byte values in one message, about four bytes of JSON per byte of body.
pub const MAX_MESSAGE: usize = 512 << 20;

pub const OP_CONTINUATION: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
pub const OP_BINARY: u8 = 0x2;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

/// The outcome of an opening handshake.
pub enum Connected {
    Open(WebSocket),
    /// The server sent the client elsewhere (`Location`).
    Redirect(String),
}

pub struct WebSocket {
    stream: TcpStream,
    buf: BytesMut,
    /// A text message being joined from fragments.
    partial: Vec<u8>,
    mask_state: u64,
    moved: Option<Moved>,
}

/// What went over a connection since that was last asked ([`WebSocket::take_moved`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// When the first of it went (or of the message that the first of it belongs to).
    pub since: Instant,
    pub sent: u64,
    pub received: u64,
    /// In how many messages (one that is still coming is not counted yet).
    pub messages: u64,
}

impl Moved {
    fn new(since: Instant) -> Moved {
        Moved { since, sent: 0, received: 0, messages: 0 }
    }
}

/// One frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

fn seed() -> u64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    (t ^ (std::process::id() as u64).rotate_left(32)) | 1
}

fn next(state: &mut u64) -> u64 {
    // xorshift64*: masks need not be secret here (no proxies between us and the device)
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// Opens `ws://<authority><path>` over a connection that reaches it. A response other than 101
/// ends in an error, except a redirect.
pub async fn connect(mut stream: TcpStream, authority: &str, path: &str) -> io::Result<Connected> {
    let _ = stream.set_nodelay(true);
    let since = Instant::now();
    let mut state = seed();
    let key_bytes: Vec<u8> = (0..2).flat_map(|_| next(&mut state).to_le_bytes()).collect();
    let key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
    // the VM service checks Host: loopback names pass
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut buf = BytesMut::with_capacity(16 * 1024);
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the handshake response is too long"));
        }
        if stream.read_buf(&mut buf).await? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the connection closed during the handshake"));
        }
    };
    // (the packets that open a connection, most of them acknowledged at once, are as many as those
    // of six messages more, on Android 12)
    let moved = Moved { since, sent: request.len() as u64, received: buf.len() as u64, messages: 8 };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    buf.advance(head_end);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let header = |name: &str| {
        head.split("\r\n")
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .find(|(n, _)| n.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
    };
    match status {
        101 => {
            let (partial, mask_state, moved) = (Vec::new(), state, Some(moved));
            Ok(Connected::Open(WebSocket { stream, buf, partial, mask_state, moved }))
        }
        301 | 302 | 303 | 307 | 308 => match header("location") {
            Some(l) => Ok(Connected::Redirect(l)),
            None => Err(io::Error::other(format!("{status_line} without a Location"))),
        },
        _ => Err(io::Error::other(format!("the WebSocket handshake was refused: {status_line}"))),
    }
}

/// A frame as bytes: masked with `mask` (a client's frames must be), or not (a server's).
pub fn encode(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    let m = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => out.push(m | n as u8),
        n if n <= u16::MAX as usize => {
            out.push(m | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(m | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(k) => {
            out.extend_from_slice(&k);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ k[i % 4]));
        }
        None => out.extend_from_slice(payload),
    }
    out
}

/// The length of the payload of the frame at the front of `buf`, and where it begins (or its mask,
/// if it has one), once that is here.
fn size(buf: &[u8]) -> Option<(u64, usize)> {
    let ([_, b1], rest) = buf.split_first_chunk()?;
    Some(match b1 & 0x7f {
        126 => (u16::from_be_bytes(*rest.first_chunk()?) as u64, 4),
        127 => (u64::from_be_bytes(*rest.first_chunk()?), 10),
        n => (n as u64, 2),
    })
}

/// One frame from the front of `buf`, when it holds a whole one (masked frames unmasked).
pub fn decode(buf: &mut BytesMut) -> io::Result<Option<Frame>> {
    let Some((len, mut at)) = size(buf) else { return Ok(None) };
    let (b0, masked) = (buf[0], buf[1] & 0x80 != 0);
    if len > MAX_MESSAGE as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("a {len}-byte WebSocket frame")));
    }
    let key = if masked {
        if buf.len() < at + 4 {
            return Ok(None);
        }
        let k = [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]];
        at += 4;
        Some(k)
    } else {
        None
    };
    let len = len as usize;
    if buf.len() < at + len {
        return Ok(None);
    }
    buf.advance(at);
    let mut payload = buf.split_to(len).to_vec();
    if let Some(k) = key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= k[i % 4];
        }
    }
    Ok(Some(Frame { fin: b0 & 0x80 != 0, opcode: b0 & 0x0f, payload }))
}

impl WebSocket {
    pub async fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send(OP_TEXT, text.as_bytes()).await
    }

    async fn send(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mask = (next(&mut self.mask_state) as u32).to_le_bytes();
        let frame = encode(opcode, payload, Some(mask));
        let moved = self.moved();
        moved.sent += frame.len() as u64;
        moved.messages += 1;
        self.stream.write_all(&frame).await
    }

    fn moved(&mut self) -> &mut Moved {
        self.moved.get_or_insert_with(|| Moved::new(Instant::now()))
    }

    /// What was sent and received since the last call, once something came: the opening handshake
    /// too, and what is here of a message that is not whole yet.
    pub fn take_moved(&mut self) -> Option<Moved> {
        // a message that came in one piece with the last one has no bytes left to count: it is said
        // for its packet
        let moved = self.moved.take_if(|m| m.received > 0 || (m.sent == 0 && m.messages > 0))?;
        if !self.buf.is_empty() || !self.partial.is_empty() {
            // the first of a message that is still coming went with the last one. (One that is here
            // is over: what is sent next would seem to have begun with it)
            let since = if self.has_next() { Instant::now() } else { moved.since };
            self.moved = Some(Moved::new(since));
        }
        Some(moved)
    }

    /// Whether the whole next message is here.
    fn has_next(&self) -> bool {
        self.partial.is_empty()
            && size(&self.buf).is_some_and(|(len, at)| len.saturating_add(at as u64) <= self.buf.len() as u64)
    }

    /// The next text message; `None` once the server closed. Cancel-safe: what has arrived stays
    /// buffered for the next call.
    pub async fn recv_text(&mut self) -> io::Result<Option<String>> {
        loop {
            while let Some(f) = decode(&mut self.buf)? {
                self.moved().messages += 1;
                match f.opcode {
                    OP_TEXT | OP_BINARY | OP_CONTINUATION => {
                        if self.partial.len() + f.payload.len() > MAX_MESSAGE {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "a WebSocket message over 512 MiB"));
                        }
                        self.partial.extend_from_slice(&f.payload);
                        if f.fin {
                            let m = std::mem::take(&mut self.partial);
                            return String::from_utf8(m).map(Some).map_err(|_| {
                                io::Error::new(io::ErrorKind::InvalidData, "a message that is not UTF-8")
                            });
                        }
                    }
                    OP_PING => self.send(OP_PONG, &f.payload).await?,
                    OP_PONG => {}
                    OP_CLOSE => {
                        let _ = self.send(OP_CLOSE, &f.payload).await;
                        return Ok(None);
                    }
                    other => {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("WebSocket opcode {other}")));
                    }
                }
            }
            let n = self.stream.read_buf(&mut self.buf).await?;
            if n == 0 {
                return Ok(None);
            }
            self.moved().received += n as u64;
        }
    }

    /// Says goodbye (best effort).
    pub async fn close(&mut self) {
        let _ = self.send(OP_CLOSE, &1000u16.to_be_bytes()).await;
        let _ = self.stream.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;

    /// Every byte is counted once, and one of a message that is still coming as part of what
    /// began when that did.
    #[tokio::test]
    async fn what_goes_over_a_connection_is_counted() {
        const UP: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        // the server sends what it is given, and says how many bytes it got
        let (say, mut said) = mpsc::unbounded_channel::<Vec<u8>>();
        let got = tokio::spawn(async move {
            let (mut got, mut buf) = (0, [0; 4096]);
            loop {
                tokio::select! {
                    n = server.read(&mut buf) => match n.unwrap() { 0 => return got, n => got += n as u64 },
                    bytes = said.recv() => if let Some(b) = bytes { server.write_all(&b).await.unwrap() },
                }
            }
        });
        say.send(UP.to_vec()).unwrap();
        let Ok(Connected::Open(mut ws)) = connect(stream, "127.0.0.1:1", "/ws").await else { panic!("not open") };
        let first = ws.take_moved().unwrap();
        assert_eq!((first.received, first.messages), (UP.len() as u64, 8));
        assert_eq!(ws.take_moved(), None);

        // a call is counted with what comes back, though half of that is still to come
        ws.send_text("a call").await.unwrap();
        assert_eq!(ws.take_moved(), None);
        let reply = encode(OP_TEXT, &[b'x'; 1000], None);
        let (a, b) = reply.split_at(400);
        say.send(a.to_vec()).unwrap();
        let half = tokio::time::timeout(std::time::Duration::from_millis(200), ws.recv_text()).await;
        assert!(half.is_err(), "it is not whole");
        let (one, sent) = (ws.take_moved().unwrap(), encode(OP_TEXT, b"a call", Some([0; 4])).len() as u64);
        assert_eq!((one.sent, one.received, one.messages), (sent, 400, 1));
        say.send(b.to_vec()).unwrap();
        assert_eq!(ws.recv_text().await.unwrap().unwrap().len(), 1000);
        let two = ws.take_moved().unwrap();
        assert_eq!((two.since, two.sent, two.received, two.messages), (one.since, 0, b.len() as u64, 1));
        assert_eq!(ws.take_moved(), None);

        // two that came in one piece are two messages, and what is sent after them is new
        let small = encode(OP_TEXT, b"small", None);
        say.send([&small[..], &small].concat()).unwrap();
        for received in [2 * small.len() as u64, 0] {
            assert_eq!(ws.recv_text().await.unwrap().as_deref(), Some("small"));
            let m = ws.take_moved().unwrap();
            assert_eq!((m.sent, m.received, m.messages), (0, received, 1));
        }
        assert_eq!(ws.take_moved(), None);
        let now = Instant::now();
        ws.send_text("a call").await.unwrap();
        say.send(small).unwrap();
        ws.recv_text().await.unwrap();
        let three = ws.take_moved().unwrap();
        assert!(three.since >= now);
        assert_eq!((three.sent, three.messages), (sent, 2));
        drop(ws);
        assert_eq!(got.await.unwrap(), first.sent + one.sent + three.sent);
    }

    #[test]
    fn frames_round_trip_masked_or_not_at_every_length_size() {
        for len in [0usize, 5, 125, 126, 1000, 65_535, 65_536, 200_000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            for mask in [None, Some([1, 2, 3, 4])] {
                let mut buf = BytesMut::from(&encode(OP_TEXT, &payload, mask)[..]);
                // nothing until the whole frame is there
                let mut half = BytesMut::from(&buf[..buf.len() / 2]);
                if len > 0 {
                    assert_eq!(decode(&mut half).unwrap(), None);
                }
                let f = decode(&mut buf).unwrap().unwrap();
                assert_eq!((f.fin, f.opcode, f.payload.len()), (true, OP_TEXT, len));
                assert_eq!(f.payload, payload);
                assert!(buf.is_empty());
            }
        }
    }
}
