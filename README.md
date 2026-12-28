<h1 align="center">traffic-police</h1>

<p align="center">
  <b>See what your Android app sends and receives, live in your terminal.</b><br>
  Every HTTP request, WebSocket message and gRPC call, next to the code that made it and the device's log.
</p>

<p align="center">
  <a href="https://github.com/git-krishnabisht/traffic-police/releases/latest"><img src="https://img.shields.io/github/v/release/git-krishnabisht/traffic-police?label=release&labelColor=2b303b&color=3b82d6" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/runs_on-macOS_%C2%B7_Linux_%C2%B7_Windows-3b82d6?labelColor=2b303b" alt="Runs on macOS, Linux and Windows">
  <img src="https://img.shields.io/badge/Android-8_to_17-3f9e55?labelColor=2b303b" alt="Android 8 to 17">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache_2.0-6b7280?labelColor=2b303b" alt="License: Apache 2.0"></a>
</p>

<p align="center">
  <a href="#install">Install</a> &nbsp;·&nbsp;
  <a href="#try-it">Try it</a> &nbsp;·&nbsp;
  <a href="#watch-your-app">Watch your app</a> &nbsp;·&nbsp;
  <a href="#a-closer-look">A closer look</a> &nbsp;·&nbsp;
  <a href="#keys">Keys</a> &nbsp;·&nbsp;
  <a href="#documentation">Documentation</a>
</p>

<p align="center">
  <img src="docs/images/overview.png" alt="traffic-police watching a shop app: a graph of the bytes received and sent at the top, the list of requests with a timeline on the left, and on the right the JSON response of the checkout request above the call stack that made it">
</p>

No proxy to set up and no certificate to install: traffic-police reads the traffic inside the app,
where it is not encrypted, and brings it to your terminal over adb. The app's HTTPS stays as it is,
pinned certificates included, and each request comes with the thread and the call stack that made
it, as in Android Studio's Network Inspector.

- **Any debuggable app.** Attach to it as it is, or add a small library to its debug build. The
  requests of Flutter code and of web pages (WebView) are in the list too.
- **Bodies you can read.** Fold JSON or query it with jq, and see protobuf (no schema needed), HTML,
  forms and images decoded.
- **Responses you can change.** Slow a request down, make it fail or rewrite what comes back,
  without touching the server.
- **It goes on where you left off.** Quit when you like: the next time you watch the app, its
  requests, its log and your place in them are there.
- **The same capture in scripts.** As text, JSON lines, HAR or session files.

## Install

**macOS** (Apple silicon) and **Linux** (x86_64):

```sh
curl -fsSL https://raw.githubusercontent.com/git-krishnabisht/traffic-police/master/install.sh | sh
```

**Windows** (x86_64), in PowerShell:

```powershell
irm https://raw.githubusercontent.com/git-krishnabisht/traffic-police/master/install.ps1 | iex
```

Open a new terminal afterwards. To update, run the same command again. To watch a device you also
need adb, which comes with Android Studio.

The [install guide](docs/guide/install.md) has the installer's options, other ways to install, and
how to build from source, which Intel Macs and Linux on ARM need for now.

## Try it

```sh
traffic-police demo
```

This needs no device: a pretend shop app makes up the traffic, and nothing leaves your machine.
`Enter` opens a request, `Esc` goes back, `4` shows the log, `?` lists every key, and `:q` `Enter`
quits. The terminal must be at least 100 columns by 30 rows.

## Watch your app

Start the app on a device or an emulator, then run:

```sh
traffic-police
```

Choose the device and the app, and its traffic appears. There are three ways into an app:

| | [Attach mode](docs/guide/attach-mode.md) | [Library mode](docs/guide/library-mode.md) | [Flutter mode](docs/guide/flutter-mode.md) |
|---|---|---|---|
| **For** | any debuggable app | your own app | Flutter apps, with no agent |
| **App changes** | none | a library in the debug build | none |
| **Sees** | OkHttp, HttpURLConnection, WebSockets, gRPC | the same, in the clients you hook | `dart:io`: package:http, dio, … |
| **Also sees** | [Flutter requests, web pages](docs/guide/attach-mode.md#flutter-apps-and-web-pages) | Flutter requests, web pages | web pages |
| **Rules** | yes | yes | no |
| **Needs** | Android 8.0 or newer | Android 8.0 or newer | Flutter 3.22 or newer |
| **Option** | `--mode attach` | none, with `-p` | `--mode flutter` |

The picker attaches to an app that does not have the library. To skip the picker, name the app:

```sh
traffic-police --mode attach -p com.example.app            # attach to the running app
traffic-police --mode attach -p com.example.app --launch   # restart it; start-up requests too
traffic-police -p com.example.app                          # library mode
traffic-police doctor -p com.example.app                   # what is wrong, and how to fix it
```

Cronet and native sockets are not captured in any mode.

## A closer look

### The device's log, beside the requests

Press `4` for Logdawg: the log as Android Studio's Logcat shows it, with its filter language, and
each request in its place among the lines. Here the app crashed right after its last request.

<p align="center">
  <img src="docs/images/logdawg.png" alt="The log view: requests with their method, status and time among the app's log lines, ending with a crash and its stack trace">
</p>

`Enter` on a request opens it, and the request's **Logs** tab has the lines the app wrote while it
ran. [More about the log](docs/guide/logdawg.md)

### Change what the app receives

Press `r` on a request for a rule that matches it, then say what the rule does: wait, fail, or
change the status, a header or the body. The form shows which captured requests it would match.

<p align="center">
  <img src="docs/images/rules.png" alt="The rule form: the rule's name, the method, host and path it matches, and its actions, which replace pending with captured in the body and delay the response by 1500 ms">
</p>

Rules live in `.traffic-police/rules.toml` in your project, so you can also edit them by hand and
share them with your team. [More about rules](docs/guide/rules.md)

### Which thread did what

Press `2` for a lane for each thread, with the requests it made.

<p align="center">
  <img src="docs/images/threads.png" alt="The thread view: one lane for each thread, with a bar for each of its requests along the time axis">
</p>

### Find, compare and share

- `/` filters the list, for example `host:*.example.com status:5xx time>500ms -type:png`.
  [All filters](docs/guide/filters.md)
- <code>&#124;</code> runs a jq filter on a JSON body, and `Enter` on a header or a value decodes a
  JWT, base64 or URL encoding.
- `d` on two requests shows what differs in their headers and bodies.
- `y` copies a request as cURL, or its URL, its headers, a body or one JSON value.
- `e` writes a HAR file, or a session file that `traffic-police open` shows as it was.

## Without the UI

```sh
traffic-police tail -p com.example.app status:5xx          # a line for each finished request
traffic-police tail -p com.example.app --json | jq .url    # JSON lines, for scripts
traffic-police record -p com.example.app --out login.trafficpolice --duration 2m
traffic-police export --har out.har --input login.trafficpolice
traffic-police open login.trafficpolice                    # in the UI; HAR files too
```

[All commands](docs/guide/commands.md)

## Keys

| Key | What it does | Key | What it does |
|---|---|---|---|
| `↑` `↓` | move | `/` | filter the list, or search in a request |
| `Enter` | open | `Space` | pause, or go on |
| `Esc` | go back | `v` | select a time range on the graph |
| `Tab` | next panel | `r` | make a rule from the request |
| `1` `2` `3` `4` | requests, threads, rules, log | `y` `e` | copy, export |
| `Ctrl+T` `l` | go to another app, or attach one | `m` | pin a request |
| `?` | show every key | `:q` | quit |

`:` runs any command by its name, and the mouse works too. You can change every key.
[All keys](docs/guide/keys.md)

## Config

The theme, the colors, the layout, the keys and more are set in
`~/.config/traffic-police/config.toml`. [All settings](docs/guide/config.md#config)

A project can name its app and its source folders in `.traffic-police/project.toml`; `Enter` on a
call stack line then opens your editor there. [Project config](docs/guide/config.md#project-config)

## Documentation

| Guide | What is in it |
|---|---|
| [Install](docs/guide/install.md) | The installer's options, other ways to install, building from source |
| [Attach mode](docs/guide/attach-mode.md) | Watch any debuggable app, with no changes to it |
| [Library mode](docs/guide/library-mode.md) | Add the library to your app's debug build |
| [Flutter mode](docs/guide/flutter-mode.md) | Watch a Flutter app's own traffic |
| [Commands](docs/guide/commands.md) | Choosing the app, the commands without the UI, session and HAR files |
| [Keys](docs/guide/keys.md) | Every key, and the mouse |
| [Filters](docs/guide/filters.md) | The filter language of the request list |
| [Rules](docs/guide/rules.md) | Changing what the app receives |
| [Logdawg](docs/guide/logdawg.md) | The device's log, and its filter language |
| [Config](docs/guide/config.md) | Every setting and color, and the project config |
| [Troubleshooting](docs/guide/troubleshooting.md) | What the messages mean, and what to do |
| [Development](docs/DEVELOPMENT.md) | Building, testing and releasing traffic-police |
| [Architecture](docs/ARCHITECTURE.md), [protocol](docs/PROTOCOL.md) | How it works inside, and what the device sends |

## Privacy

traffic-police sends nothing anywhere: there is no telemetry, and it talks to nothing but adb.

It also hides nothing from you. Tokens, cookies and personal data appear exactly as the app sent and
received them, on the screen, in copies and in all it prints and saves, and the log appears as the
apps wrote it. Treat screenshots and exported files like the app's own logs.

What you captured stays on your computer after you quit, so that you can go on with it: in
`~/.local/state/traffic-police/sessions`, for your user only, until you have not used it for a week.
You can [clear it, keep it for longer, or keep nothing](docs/guide/commands.md#when-you-quit).

## License

traffic-police is licensed under the [Apache License, Version 2.0](LICENSE). The attach mode agent
contains slicer from the Android Open Source Project (Apache-2.0) and uses the JVMTI header (GPL-2.0
with the Classpath exception); their texts are in `android/attach-agent/third_party`. Each release
lists the licenses of everything in its programs in `THIRD-PARTY-LICENSES.txt`.
