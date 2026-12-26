//! A running app's own static fields, over JDWP (`jdwp:<pid>`), the debugger protocol every
//! debuggable process speaks: a handful of commands and out again. Nothing in the app is
//! suspended or changed. Flutter mode asks an app where its Dart VM service is this way
//! (ARCHITECTURE.md §5.16); it takes 5 ms on Android 8 and 25 ms on Android 12, where the first
//! connection loads ART's JDWP agent.
//!
//! A packet is `[u32 length][u32 id]`, then of a command `[u8 0][u8 set][u8 command]` and of a
//! reply `[u8 0x80][u16 error]`, then the data; everything is big-endian, and a length counts the
//! 11 bytes before the data. The process sends commands too (its events, DDMS chunks): they are
//! skipped.

use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::{Adb, AdbError, Result, TransportId, read_exact};

const HANDSHAKE: &[u8; 14] = b"JDWP-Handshake";
/// How long the process has to answer the handshake.
const ANSWER: Duration = Duration::from_secs(2);
/// No reply asked for here is longer (a class's fields are a few KB).
const MAX_REPLY: usize = 4 << 20;

/// `(command set, command)`.
const ID_SIZES: (u8, u8) = (1, 7);
const CLASSES_BY_SIGNATURE: (u8, u8) = (1, 2);
const DISPOSE: (u8, u8) = (1, 6);
const FIELDS: (u8, u8) = (2, 4);
const GET_VALUES: (u8, u8) = (2, 6);
const STRING_VALUE: (u8, u8) = (10, 1);

/// A class's status: its fields can be asked for.
const PREPARED: u32 = 2;
/// A field's modifiers.
const STATIC: u32 = 8;

/// What a process says about a static `String` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticString {
    Value(String),
    /// The class is loaded, and the field is null or not there.
    Unset,
    /// The process has not loaded the class.
    NoClass,
    /// The process does not talk: another debugger has it (one at a time may).
    Busy,
}

impl Adb {
    /// The first of `class`'s static `String` fields `fields` that is set in process `pid`
    /// (`class` as in Java: `com.example.Thing`). [`AdbError::Fail`] when the process is not
    /// there or not debuggable.
    pub async fn static_string(&self, id: TransportId, pid: u32, class: &str, fields: &[&str]) -> Result<StaticString> {
        let service = format!("jdwp:{pid}");
        let mut s = self.open_service(id, &service).await?;
        // Android 9 and newer leave a second debugger waiting, Android 8 hangs up on it
        let shake = async {
            s.write_all(HANDSHAKE).await?;
            let mut answer = [0u8; HANDSHAKE.len()];
            read_exact(&mut s, &mut answer).await?;
            Ok::<_, AdbError>(answer)
        };
        match tokio::time::timeout(ANSWER, shake).await {
            Ok(Ok(answer)) if &answer == HANDSHAKE => {}
            Ok(Ok(answer)) => return Err(AdbError::Protocol(format!("{service} answered {answer:?}"))),
            Ok(Err(_)) | Err(_) => return Ok(StaticString::Busy),
        }
        self.timed(&service, async {
            let mut vm = Jdwp { s, last_id: 0 };
            let found = vm.static_string(class, fields).await?;
            // says goodbye, so that the process forgets this debugger at once
            let _ = vm.call(DISPOSE, &[]).await;
            Ok(found)
        })
        .await
    }
}

struct Jdwp {
    s: TcpStream,
    last_id: u32,
}

impl Jdwp {
    async fn static_string(&mut self, class: &str, fields: &[&str]) -> Result<StaticString> {
        let mut sizes = self.call(ID_SIZES, &[]).await?;
        let field_id = sizes.u32()? as usize;
        let _method_id = sizes.u32()?;
        let object_id = sizes.u32()? as usize;
        let class_id = sizes.u32()? as usize;

        let signature = format!("L{};", class.replace('.', "/"));
        let mut classes = self.call(CLASSES_BY_SIGNATURE, &string(&signature)).await?;
        // several when several class loaders have it
        let mut found = StaticString::NoClass;
        for _ in 0..classes.u32()? {
            let _kind = classes.take(1)?;
            let class = classes.take(class_id)?.to_vec();
            if classes.u32()? & PREPARED == 0 {
                continue;
            }
            found = StaticString::Unset;
            let mut list = self.call(FIELDS, &class).await?;
            let mut ids = vec![None; fields.len()];
            for _ in 0..list.u32()? {
                let id = list.take(field_id)?.to_vec();
                let (name, signature, modifiers) = (list.string()?, list.string()?, list.u32()?);
                if let Some(i) = fields.iter().position(|f| *f == name)
                    && signature == "Ljava/lang/String;"
                    && modifiers & STATIC != 0
                {
                    ids[i] = Some(id);
                }
            }
            for id in ids.into_iter().flatten() {
                let mut values = self.call(GET_VALUES, &[&class[..], &1u32.to_be_bytes(), &id].concat()).await?;
                let (_count, _tag) = (values.u32()?, values.take(1)?);
                let object = values.take(object_id)?.to_vec();
                if object.iter().any(|b| *b != 0) {
                    return Ok(StaticString::Value(self.call(STRING_VALUE, &object).await?.string()?));
                }
            }
        }
        Ok(found)
    }

    /// Sends a command and returns its reply's data.
    async fn call(&mut self, (set, command): (u8, u8), data: &[u8]) -> Result<Reply> {
        self.last_id += 1;
        let mut packet = Vec::with_capacity(11 + data.len());
        packet.extend_from_slice(&(11 + data.len() as u32).to_be_bytes());
        packet.extend_from_slice(&self.last_id.to_be_bytes());
        packet.extend_from_slice(&[0, set, command]);
        packet.extend_from_slice(data);
        self.s.write_all(&packet).await?;
        loop {
            let mut head = [0u8; 11];
            read_exact(&mut self.s, &mut head).await?;
            let [l0, l1, l2, l3, i0, i1, i2, i3, flags, e0, e1] = head;
            let len = u32::from_be_bytes([l0, l1, l2, l3]) as usize;
            if !(11..=MAX_REPLY).contains(&len) {
                return Err(AdbError::Protocol(format!("a JDWP packet of {len} bytes")));
            }
            let mut data = vec![0u8; len - 11];
            read_exact(&mut self.s, &mut data).await?;
            if flags & 0x80 == 0 || u32::from_be_bytes([i0, i1, i2, i3]) != self.last_id {
                continue;
            }
            return match u16::from_be_bytes([e0, e1]) {
                0 => Ok(Reply { data, at: 0 }),
                e => Err(AdbError::Protocol(format!("JDWP error {e} for command {set}.{command}"))),
            };
        }
    }
}

fn string(s: &str) -> Vec<u8> {
    [&(s.len() as u32).to_be_bytes()[..], s.as_bytes()].concat()
}

/// A reply's data, read from the front.
struct Reply {
    data: Vec<u8>,
    at: usize,
}

impl Reply {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(n).filter(|end| *end <= self.data.len());
        let Some(end) = end else { return Err(AdbError::Protocol("a JDWP reply that ends early".into())) };
        let from = std::mem::replace(&mut self.at, end);
        Ok(&self.data[from..end])
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn string(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}
