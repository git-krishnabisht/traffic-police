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
| **DETACHED** | The app exited: it crashed, was stopped, or was swiped away. [Open it again](#when-the-app-exits), and capture goes on |
| **FAILED** | The app cannot be watched, for the reason shown ([Troubleshooting](troubleshooting.md)) |
| **REPLAY** | An opened file |

One traffic-police watches a process at a time: a second one takes over, and the first shows
DETACHED. Picking the app again there (`A`) takes it back.

### When the app exits

Everything captured stays on the screen, with your filter and your place in the list. Open the app
again, and traffic-police attaches to it by itself: its requests go on below the earlier ones, and
the graph marks where it exited and where it started. The same happens after the phone or the
emulator restarts, and in every [mode](../../README.md#watch-your-app). An app that only goes to the
background stays attached.

### When you quit

The next time you watch the app, traffic-police goes on where you left off. Its requests and its log
are there, and so are your filter, your pins, the request you had open and your place in it.

- **If the app kept running**, the requests it made meanwhile are added (it keeps its last 1,000),
  and so is what the device logged. A WebSocket that stayed open goes on in its row. What
  [Flutter code and web pages](attach-mode.md#flutter-apps-and-web-pages) did while traffic-police
  was closed is missing: nothing on the device keeps it.
- **If the app was started again**, its new requests go on below the earlier ones, as when it
  [exits](#when-the-app-exits) while you watch.

Sessions are kept on your computer, in `~/.local/state/traffic-police/sessions` (on Windows
`%LOCALAPPDATA%\traffic-police\sessions`), one for each app on each device. Only your user can read
them, and they hold everything as it was captured, **tokens and passwords too**.

| To | Do this |
|---|---|
| remove what is kept of an app | press `x` in its session: it is cleared on the disk too. In [the log](logdawg.md), `x` clears the log |
| keep sessions for longer, or none at all | set [`keep_sessions`](config.md#storage). A session that you have not used for 7 days is removed when traffic-police starts |
| see how many there are, and their size | run `traffic-police doctor`. A session takes 512 MB at most when you go on with it, and as much log as [`[logdawg] keep`](config.md#the-log) says; the oldest requests and lines go first, and pinned requests stay |
| keep one for good, or share it | save it to a [file](keys.md#copy-save-and-export) with `e` |

This is so in the UI only: `tail`, `record`, `export`, `open` and `demo` keep nothing. When two
traffic-polices watch the same app, the first one has its session; the second begins an empty one,
which is not kept, and says so.

### Several apps at once

Press `A` (or `:app`) to attach another app. The app picker opens on the device of the app you are
looking at (`Esc` there lists the devices), and watches the app you pick as the picker at the start
does: the agent is attached to an app without the library. `:q` goes back without picking.

The apps from before stay attached, and are captured while you look at another one. The header
counts them (`+1 app`).

Press `Ctrl+T` and then `l` (or `:apps`) for the list of apps. It has the attached ones first, each
with its state, its requests, and how many of them came since you left it. Below them, under **Ready
to attach**, are the other apps you can attach.

| Key | What it does |
|---|---|
| `Enter`, or its number | goes to the app. It is as you left it: its requests, log, view, filter, open request and place in the list. An app that is ready to attach is attached first |
| `A` | opens the app picker |
| `Delete` or `Backspace` | detaches the app. Attach it again, and it goes on [where you left off](#when-you-quit) (with `keep_sessions = 0` its requests are gone, so it asks first) |
| `Esc` | closes the list |

Ready to attach is every debuggable app that runs on one of your devices, whether capture runs in it
already or not. With `--mode library` it is the apps that run capture (with the library, or with the
agent from an earlier session), and with `--mode flutter` the Flutter apps. The list follows what
you open and close while you look at it. An app that Android froze in the background can be attached
too: its capture starts when you open it.

[Rules](rules.md) apply to all attached apps; `Space` pauses the one on the screen.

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
  `--mode attach` or `--mode flutter`, what that mode needs), and whether its [Flutter requests and
  web pages](attach-mode.md#flutter-apps-and-web-pages) can be read. It changes nothing and exits
  with 1 when a check fails.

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
| `--restart-after SECS` | Make the app die and start again, to see it DETACHED and attached again |
| `--theme dark\|light\|auto` | Color theme (`auto` reads `COLORFGBG` if your terminal sets it) |
| `--no-images` | Draw images with half-blocks instead of terminal graphics |
| `--log-file PATH` | Write the log somewhere else |

The last three work with every command.
