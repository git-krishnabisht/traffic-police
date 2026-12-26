//! The debugger side of a fake process (`jdwp:<pid>`): enough of JDWP for
//! `Adb::static_string`, which asks for the static `String` fields of a loaded class.

use std::collections::BTreeMap;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The process's loaded classes (`com.example.Thing`), and their static `String` fields.
pub(crate) type Classes = BTreeMap<String, BTreeMap<String, Option<String>>>;

const HANDSHAKE: &[u8; 14] = b"JDWP-Handshake";
/// Field, method, object, reference type and frame ids: not all alike, though ART's are.
const ID_SIZES: [u32; 5] = [4, 4, 8, 8, 8];

fn packet(id: u32, kind: [u8; 3], data: &[u8]) -> Vec<u8> {
    [&(11 + data.len() as u32).to_be_bytes()[..], &id.to_be_bytes(), &kind, data].concat()
}

fn string(s: &str) -> Vec<u8> {
    [&(s.len() as u32).to_be_bytes()[..], s.as_bytes()].concat()
}

fn number(bytes: &[u8]) -> usize {
    bytes.iter().fold(0, |n, b| (n << 8) | usize::from(*b))
}

pub(crate) async fn serve(mut s: TcpStream, classes: Classes) -> std::io::Result<()> {
    let mut hand = [0u8; 14];
    s.read_exact(&mut hand).await?;
    if &hand != HANDSHAKE {
        return Ok(());
    }
    s.write_all(HANDSHAKE).await?;
    // a process has something to say of its own (DDMS's name chunk), before any reply
    s.write_all(&packet(0x4000_0000, [0, 199, 1], b"APNM\0\0\0\0")).await?;
    loop {
        let mut head = [0u8; 11];
        s.read_exact(&mut head).await?;
        let id = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        let mut data = vec![0u8; number(&head[..4]) - 11];
        s.read_exact(&mut data).await?;
        // a class's id is its place, from 1; a field's likewise; a string's is both
        let fields = |class: &[u8]| classes.values().nth(number(class) - 1).cloned().unwrap_or_default();
        let answer: Option<Vec<u8>> = match (head[9], head[10]) {
            (1, 7) => Some(ID_SIZES.iter().flat_map(|n| n.to_be_bytes()).collect()),
            (1, 2) => {
                let signature = String::from_utf8_lossy(&data[4..]).into_owned();
                let name = signature.trim_start_matches('L').trim_end_matches(';').replace('/', ".");
                Some(match classes.keys().position(|c| *c == name) {
                    None => 0u32.to_be_bytes().to_vec(),
                    // one that is only loaded so far (another class loader's), then the real one
                    Some(i) => [
                        &2u32.to_be_bytes()[..],
                        &[1],
                        &999u64.to_be_bytes(),
                        &0u32.to_be_bytes(),
                        &[1],
                        &(i as u64 + 1).to_be_bytes(),
                        &7u32.to_be_bytes(),
                    ]
                    .concat(),
                })
            }
            (2, 4) => {
                let fields = fields(&data);
                let mut out = (fields.len() as u32 + 1).to_be_bytes().to_vec();
                for (i, name) in fields.keys().enumerate() {
                    out.extend_from_slice(&(i as u32 + 1).to_be_bytes());
                    out.extend(string(name));
                    out.extend(string("Ljava/lang/String;"));
                    out.extend_from_slice(&0x0au32.to_be_bytes());
                }
                out.extend_from_slice(&500u32.to_be_bytes());
                out.extend(string("count"));
                out.extend(string("I"));
                out.extend_from_slice(&0x0au32.to_be_bytes());
                Some(out)
            }
            (2, 6) => {
                let (class, field) = (number(&data[..8]), number(&data[12..16]));
                let set = fields(&data[..8]).values().nth(field - 1).is_some_and(Option::is_some);
                let object = if set { (class << 16 | field) as u64 } else { 0 };
                Some([&1u32.to_be_bytes()[..], if set { b"s" } else { b"L" }, &object.to_be_bytes()].concat())
            }
            (10, 1) => {
                let object = number(&data);
                let field = fields(&((object >> 16) as u64).to_be_bytes()).into_values().nth((object & 0xffff) - 1);
                field.flatten().map(|v| string(&v))
            }
            (1, 6) => Some(Vec::new()),
            _ => None,
        };
        match answer {
            Some(data) => s.write_all(&packet(id, [0x80, 0, 0], &data)).await?,
            // NOT_IMPLEMENTED
            None => s.write_all(&packet(id, [0x80, 0, 99], &[])).await?,
        }
        if (head[9], head[10]) == (1, 6) {
            return Ok(());
        }
    }
}
