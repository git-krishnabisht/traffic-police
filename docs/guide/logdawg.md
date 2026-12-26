# Logdawg: the device's log

Press `4` for Logdawg: the device's log, as Android Studio's Logcat shows it, on the same timeline
as the requests. It is read over adb, the way `logcat` reads it, whenever you watch an app (library,
attach or flutter mode), so the app needs nothing for it.

<p align="center">
  <img src="../images/logdawg.png" alt="The log view: requests with their method, status and time among the app's log lines, ending with a crash and its stack trace">
</p>

## What it shows

It starts with your app's lines, `package:mine`: every line written under the app's user id, from
all its processes and across restarts.

Everything the device still keeps from before the session started comes first, as in Android Studio,
so after `:q` a new run shows the app's earlier lines again, as far back as the device's log goes
(Developer options → Logger buffer sizes sets how much it keeps).

Each line shows its time (`t` switches between the time since the start and the wall clock), the
process and thread ids, the tag, the process's name (on a wide screen), the level and the message; a
message of several lines, a stack trace say, takes the rows it needs.

| Key | What it does |
|---|---|
| `Enter` | opens a line with all its fields, or a request in view 1 |
| `y` | copies a line as `logcat -v threadtime` prints it, or a request as cURL |
| `/` | changes [the filter](#the-filter) |
| `R` | hides the requests, or shows them again |
| `G` | follows new lines again; they are followed while the cursor is on the newest |
| `Space` | pauses the log. Nothing more is read until `Space` again, which brings what the device logged meanwhile too, while the device still has it. (In views 1 to 3 `Space` pauses the network capture.) |
| `F` | freezes the view |
| `x` | clears the log (asks first); the requests stay |
| `1` | goes back to the requests |

`4` always puts the focus on the log, also from a request's tabs.

## The requests among the lines

A `⇄ request` row marks each request's start, with its method, status and time (live while it runs)
and its URL, among the lines in time order. (`[logdawg] requests` in the
[config](config.md#config) starts without them.)

A range selected on the graph (`v`) holds here as in view 1: the lines in it and the requests that
overlap it, until `Esc`.

A request's own **Logs** tab (its fifth) lists the app's lines from its start to its end, with `▶` on
the lines of the thread that made it.

Session files keep the log (from `e` in the UI: all of it, or with some requests the lines from the
first one's start to the last one's end), and `open` shows it in view 4.

## The filter

| Filter (`/`) | Matches |
|---|---|
| `package:mine` | the app's lines; `package:shop` (or `process:shop`) a process whose name contains the text |
| `tag:OkHttp`, `tag=:OkHttp`, `tag~:Ok.*p` | a tag that contains the text, is exactly it, or matches the regular expression |
| `message:timeout` (or `msg:`) | a message that contains the text (`=:` and `~:` work too) |
| `timeout`, `"connection refused"`, `line:timeout` | the tag, the message or the process's name |
| `/regex/`, `/regex/i` | the same, by a regular expression (`/i`: any case) |
| `level:warn`, `level:w` | warnings and above: verbose, debug, info, warn, error, assert, or their first letters |
| `is:crash`, `is:stacktrace`, `is:error` | a crash (Java or native); a message with a Java stack trace in it; exactly that level |
| `age:30s`, `age:5m`, `age:2h`, `age:1d` | lines newer than that, by the device's clock |
| `pid:4312`, `tid:4331`, `uid:10234` | a process, thread or user id |

The language is Android Studio's:

- `-` in front of a term (or of parentheses) rules it out: `package:mine -tag:OkHttp`.
- `a | b` is either, `a & b` both, `&` goes before `|`, and parentheses group, so
  `(tag:OkHttp | level:error) & package:mine` reads as it does in Studio.
- Without operators, terms with the same key are alternatives (`tag:OkHttp tag:Retrofit`: either
  one) and everything else must hold, each word without a key too.
- Case does not matter. Quotes (`"…"` or `'…'`) keep spaces in a value, and a space may follow the
  colon (`tag: OkHttp`).
- An empty filter shows every line of every app.

A filter that does not parse is marked where it breaks, and the previous one stays.

## Settings

`[logdawg]` in the [config](config.md#config) sets the filter a session starts with, which of
logcat's buffers are read, how much history and how much memory the lines may use (the oldest go
first), or turns the log off.
