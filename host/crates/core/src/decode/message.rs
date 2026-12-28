//! WebSocket messages in pretty format: JSON indented, also where the library on top of the socket
//! puts something before it, or sends several in one message.

use super::doc::{Budget, StyledLine, text_lines_in};
use super::json;

/// A message in pretty format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pretty {
    /// What stands before the JSON (mostly nothing): Socket.IO's `42/chat,`, STOMP's headers.
    pub before: String,
    pub lines: Vec<StyledLine>,
    /// The budget ran out: the rest is not in `lines`.
    pub cut: bool,
}

/// What Socket.IO's packet type or a log line's `[INFO]` may put before the JSON has at most so many
/// brackets.
const TRIES: usize = 4;
/// SignalR ends each of its records with it.
const RECORD: char = '\u{1e}';

/// `message` in pretty format, within `budget`; `cut` says it is the start of a longer one. `None`
/// when no JSON is in it that would look different: text, a number (Socket.IO's pings are `2` and
/// `3`), `{}`, bytes.
pub fn pretty(message: &[u8], cut: bool, budget: &mut Budget) -> Option<Pretty> {
    let text = match std::str::from_utf8(message) {
        Ok(t) => t,
        // a character cut in two at the end
        Err(e) if cut && e.error_len().is_none() => std::str::from_utf8(&message[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    // (STOMP ends its frames with a 0)
    let text = text.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, RECORD | '\0'));
    let several = text.contains(RECORD);
    let first = if several { None } else { ends_in_json(text, 1, cut, budget) };
    let (before, lines) = match first {
        Some((at, lines)) => (text[..at].trim(), lines),
        None => match records(text, if several { RECORD } else { '\n' }, cut, budget) {
            Some(lines) => ("", lines),
            None => {
                let (at, lines) = ends_in_json(text, TRIES, cut, budget)?;
                (text[..at].trim(), lines)
            }
        },
    };
    (lines.len() > 1).then(|| Pretty { before: before.to_string(), lines, cut: budget.spent() })
}

/// The JSON that `text` ends with, and where it begins: at one of its first `tries` brackets. The
/// lines before it are taken from the budget too.
fn ends_in_json(text: &str, tries: usize, cut: bool, budget: &mut Budget) -> Option<(usize, Vec<StyledLine>)> {
    for (at, _) in text.match_indices(['{', '[']).take(tries) {
        let (before, mut left) = (text[..at].trim(), *budget);
        if !before.is_empty() && !before.split('\n').all(|l| left.take(l.len())) {
            return None;
        }
        if let Ok(mut doc) = json::parse_in(&text.as_bytes()[at..], &mut left, cut) {
            if left.spent() {
                // the line that says so: whoever shows it says how to see the rest
                doc.lines.pop();
            }
            *budget = left;
            return Some((at, doc.lines.into_iter().map(|l| l.line).collect()));
        }
    }
    None
}

/// Several in one message, one below the other: those that are JSON indented, the others as they
/// are. `None` when there is one, or no JSON in any.
fn records(text: &str, end: char, cut: bool, budget: &mut Budget) -> Option<Vec<StyledLine>> {
    let (mut lines, mut any) = (Vec::new(), false);
    let mut all = text.split(end).filter(|r| !r.trim().is_empty()).peekable();
    let first = all.next()?;
    all.peek()?;
    let mut all = std::iter::once(first).chain(all).peekable();
    while let Some(record) = all.next() {
        if budget.spent() {
            break;
        }
        let mut left = *budget;
        // only the last one can be cut
        let json = ends_in_json(record, TRIES, cut && all.peek().is_none(), budget);
        any |= json.is_some();
        let before = record[..json.as_ref().map_or(record.len(), |(at, _)| *at)].trim();
        if !before.is_empty() {
            let room = if json.is_some() { &mut left } else { &mut *budget };
            let mut text = text_lines_in(before, room);
            if room.spent() {
                text.pop();
                budget.spend();
            }
            lines.extend(text);
        }
        lines.extend(json.map(|(_, lines)| lines).unwrap_or_default());
    }
    any.then_some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What comes before the JSON, and the lines.
    fn shown(message: &str) -> Option<(String, String)> {
        let p = pretty(message.as_bytes(), false, &mut Budget::default())?;
        assert!(!p.cut);
        Some((p.before, p.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")))
    }

    #[test]
    fn json_is_indented_also_after_what_a_library_puts_before_it() {
        let both = |before: &str, lines: &str| Some((before.to_string(), lines.to_string()));
        assert_eq!(shown(r#"{"type":"ping","n":1}"#), both("", "{\n  \"type\": \"ping\",\n  \"n\": 1\n}"));
        // Socket.IO: the packet's type, the namespace, and the number of a call to be answered
        let event = "[\n  \"SAY\",\n  {\n    \"to\": \"all\"\n  }\n]";
        assert_eq!(shown(r#"42["SAY",{"to":"all"}]"#), both("42", event));
        assert_eq!(shown(r#"42/chat,["SAY",{"to":"all"}]"#), both("42/chat,", event));
        assert_eq!(shown(r#"42/chat,17["SAY",{"to":"all"}]"#), both("42/chat,17", event));
        assert_eq!(shown(r#"0{"sid":"a","pingInterval":25000}"#).unwrap().0, "0");
        // SockJS, and STOMP with the 0 at its end
        assert_eq!(shown(r#"a["x"]"#), both("a", "[\n  \"x\"\n]"));
        let stomp = "MESSAGE\ndestination:/topic/a\ncontent-type:application/json\n\n{\n \"a\": 1\n}\n\0";
        assert_eq!(
            shown(stomp),
            both("MESSAGE\ndestination:/topic/a\ncontent-type:application/json", "{\n  \"a\": 1\n}")
        );
        // brackets before it that are not JSON
        assert_eq!(shown(r#"[INFO] [app] sent {"a":1}"#), both("[INFO] [app] sent", "{\n  \"a\": 1\n}"));
    }

    #[test]
    fn several_in_one_message_are_all_indented() {
        let one = "{\n  \"a\": [\n    1\n  ]\n}\n{\n  \"b\": 2\n}";
        // SignalR's records, and JSON lines
        assert_eq!(shown("{\"a\":[1]}\u{1e}{\"b\":2}\u{1e}"), Some((String::new(), one.into())));
        assert_eq!(shown("{\"a\":[1]}\n{\"b\":2}\n"), Some((String::new(), one.into())));
        assert_eq!(shown("{\"a\":1}\u{1e}").unwrap().1, "{\n  \"a\": 1\n}");
        // what is no JSON among them stays as it is
        assert_eq!(shown("hello\n42[\"x\"]\nbye").unwrap().1, "hello\n42\n[\n  \"x\"\n]\nbye");
    }

    #[test]
    fn a_message_without_json_has_no_pretty_format() {
        for text in [
            "",
            "2",
            "3probe",
            "hello [there]",
            "see {this}",
            "\"text\"",
            "{}",
            "42[]",
            "a\nb",
            "{\"a\":1} and on",
            "\0",
        ] {
            assert_eq!(shown(text), None, "{text:?}");
        }
        assert_eq!(pretty(&[0x82, 0xff, b'{', b'}'], false, &mut Budget::default()), None);
    }

    #[test]
    fn the_start_of_a_message_shows_as_far_as_it_goes() {
        let text = |p: &Pretty| p.lines.iter().map(|l| l.text.trim().to_string()).collect::<Vec<_>>();
        // cut by the capture, in the middle of a character
        let long = r#"42["SAY",{"who":"Åse","what":"é"#;
        let p = pretty(&long.as_bytes()[..long.len() - 1], true, &mut Budget::default()).unwrap();
        assert_eq!(
            (p.before.as_str(), text(&p), p.cut),
            ("42", vec!["[".into(), "\"SAY\",".into(), "{".into(), "\"who\": \"Åse\",".into()], false)
        );
        assert_eq!(pretty(long.as_bytes(), false, &mut Budget::default()), None, "nothing says that it is cut");
        // by the lines that it may take, without the line that says so
        let p = pretty(br#"{"a":[1,2,3,4],"b":5}"#, false, &mut Budget::new(4, 1000)).unwrap();
        assert_eq!((text(&p), p.cut), (vec!["{".into(), "\"a\": [".into(), "1,".into(), "2,".into()], true));
        let two = "{\"a\":[1,2]}\u{1e}{\"b\":[3,4]}";
        let p = pretty(two.as_bytes(), false, &mut Budget::new(6, 1000)).unwrap();
        assert_eq!((p.lines.len(), p.cut), (6, true));
        // what is before the JSON takes from them too (random messages found that it did not)
        let events = "42/chat,{\"a\":[1,2]}\u{1e}42/chat,{\"b\":[3,4]}\u{1e}";
        let p = pretty(events.as_bytes(), false, &mut Budget::new(10, 1000)).unwrap();
        assert_eq!((p.lines.len(), text(&p)[7..].join(" "), p.cut), (10, "42/chat, { \"b\": [".into(), true));
        assert_eq!(pretty(b"one\ntwo\n{\"a\":[1,2]}", false, &mut Budget::new(2, 1000)), None);
        let mixed = "{\"a\":1}\none\ntwo\nthree\n{\"b\":2}";
        for (most, shows) in [(1, 1), (4, 4), (5, 5), (6, 6), (7, 7), (9, 9)] {
            let p = pretty(mixed.as_bytes(), false, &mut Budget::new(most, 1000));
            let p = p.map(|p| (p.lines.len(), p.cut, p.lines.iter().any(|l| l.text.starts_with('…'))));
            assert_eq!(p, (most > 1).then_some((shows, most < 9, false)), "{most} lines");
        }
    }
}
