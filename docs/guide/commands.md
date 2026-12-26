# Commands

| Command | What it does |
|---|---|
| `traffic-police` | Watches an app in the UI |
| `traffic-police demo` | Shows the UI with a pretend app; no device needed |
| `traffic-police open FILE` | Opens a saved session, or a HAR file from any tool |
| `traffic-police tail` | Prints a line for each finished request, as text or as JSON |
| `traffic-police record` | Records a session file |
| `traffic-police export` | Writes a HAR file, from a saved session or from a live app |
| `traffic-police doctor` | Says what is wrong, and how to fix it |

`traffic-police --help` and `traffic-police <command> --help` list every option.

## Choose the device and the app

```sh
traffic-police                                                     # choose the device and the app
traffic-police -p com.example.app                                  # its main process
traffic-police -s emulator-5554 -p com.example.app --launch        # start the app first
traffic-police -p com.example.app --process com.example.app:sync   # another process
traffic-police -p com.example.app --follow                         # keep watching across restarts
```

`-s` chooses the device, by its serial from `adb devices`; with only one connected you do not need
it. With `-p` the app needs the traffic-police [library](library-mode.md); `--mode attach` watches
[any debuggable app](attach-mode.md), and `--mode flutter` [a Flutter app](flutter-mode.md). A
project can name its app in its [project config](config.md#project-config), so that you need no `-p`
and no picker.

Requests the app made before traffic-police connected are shown too (the runtime keeps the last
1,000, or [what `TrafficPolice.buffer` says](library-mode.md#what-the-app-keeps-for-later)).

### What the header says

| State | What it means |
|---|---|
| **LIVE** | The app is being watched |
| **PAUSED** | You pressed `Space`: the app stops recording new requests |
| **FROZEN** | You pressed `F`: the view stands still, and the capture continues |
| **WAITING** | For the device, for the app to start, or for Android to unfreeze a cached app |
| **DETACHED** | The app exited; everything captured stays on screen. With `--follow`, a restarted app continues as a new segment of the same timeline |
| **FAILED** | The app cannot be watched, for the reason shown ([Troubleshooting](troubleshooting.md)) |
| **REPLAY** | An opened file |

One traffic-police watches a process at a time: a second one takes over, and the first shows
DETACHED.

### Another app, without quitting

Press `A` (or `:app`): the app picker opens on the session's device (`Esc` there lists the devices).
Picking a debuggable app moves the network capture and the [log](logdawg.md)'s `package:mine` to it,
the way the picker at the start would watch it (the agent is attached to an app without the
library). The requests and lines so far stay, and the timeline marks the switch. `:q` in the picker
goes back to the session.

## Without the UI

```sh
traffic-police tail -p com.example.app                        # a line per finished request
traffic-police tail -p com.example.app --json status:5xx | jq .url   # JSON lines
traffic-police tail -p com.example.app --events               # every captured message
traffic-police record -p com.example.app --out login.trafficpolice --duration 2m
traffic-police export --har out.har --input login.trafficpolice --filter 'host:api.*'
traffic-police export --har out.har -p com.example.app --duration 60s
traffic-police open login.trafficpolice                       # or a .har from any tool
traffic-police doctor -p com.example.app                      # what is wrong, and how to fix it
traffic-police tail --mode attach -p com.example.app --launch # attach mode, from the start
```

- **`tail`** runs until `Ctrl+C`, `--duration`, or the app's exit (`--follow` waits for it to start
  again). `--bodies` adds bodies to `--json` lines, whose fields are in
  [PROTOCOL.md, Appendix B](../PROTOCOL.md#appendix-b-ndjson-output-of-traffic-police-tail).
- **`record`** writes the file as it captures (with `--filter`, only matching requests, at the end).
- **`doctor`** checks adb, the config, the terminal and clipboard, the project's `rules.toml`, each
  device, and with `--package` that the app is installed, debuggable and capturing (with
  `--mode attach` or `--mode flutter`, what that mode needs). It changes nothing and exits with 1
  when a check fails.

Like the UI, `tail` and `record` begin with the requests the app made before they connected (the app
keeps its last 1,000), and they apply your [rules](rules.md). Status goes to stderr, data to stdout;
a capture that fails (the app cannot be attached to, say) exits with 1.

The [filters](filters.md) are those of the UI.

## Session and HAR files

Session files keep everything as captured (timings, threads, stacks, bodies, pins, and the device's
log when the UI saves one), so `open` shows a session as it was. HAR files from browsers and other
tools open too; their bodies are shown decoded, and the transferred (compressed) sizes are not kept.

## The demo

```sh
traffic-police demo
```

A pretend shop app (`com.example.shop`, a debug build talking to a dev server on
`http://localhost:8080` and to example.com hosts) signs in, opens a session, lists products, adds
one to the cart and checks out, then polls the order's status every 1.5 s until a rule marks the
payment captured.

Around that: telemetry, a notifications poll with gzip JSON, an avatar image, a redirect, a 404, a
500 HTML page, a timeout, a cancelled call, a multipart review upload, a protobuf body and a 5 MB
download, on several threads, and the log the app and its system would write (press `4`). Nothing
leaves your machine: the traffic is made up.

| Option | What it does |
|---|---|
| `--seed N` | Different traffic (the same seed always gives the same traffic) |
| `--speed X` | Run simulated time faster, e.g. `--speed 3` |
| `--restart-after SECS` | Make the app die and restart, to see DETACHED and re-attach markers |
| `--theme dark\|light\|auto` | Color theme (`auto` reads `COLORFGBG` if your terminal sets it) |
| `--no-images` | Draw images with half-blocks instead of terminal graphics |
| `--log-file PATH` | Write the log somewhere else |

The last three work with every command.
