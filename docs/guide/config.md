# Config

There are two files, and both are optional: your own settings, and those of a project.
`traffic-police doctor` reports mistakes in either with their line.

**On this page:** [Your settings](#your-settings) ([the screen](#the-screen) · [the graph](#the-graph)
· [the list](#the-list) · [an open request](#an-open-request) · [colors](#colors) · [keys](#keys) ·
[capture](#capture) · [the log](#the-log) · [adb](#adb) · [storage](#storage)) ·
[Project config](#project-config)

## Your settings

They go in `~/.config/traffic-police/config.toml` (`$XDG_CONFIG_HOME/traffic-police` if set;
`%APPDATA%\traffic-police` on Windows; or the file `TRAFFIC_POLICE_CONFIG` names). Write only what
you want to change:

```toml
[ui]
columns = ["method", "host"]
sort = "status desc"

[colors]
accent = "#61afef"

[keymap]
pause = "p"
```

The tables below have every setting and what it is when you do not set it.

### The screen

In `[ui]`:

| Setting | Default | What it does |
|---|---|---|
| `theme` | `"auto"` | `"dark"`, `"light"`, or `"auto"`: what `COLORFGBG` says if your terminal sets it, else dark. `--theme` wins |
| `borders` | `"rounded"` | `rounded`, `plain`, `double` or `thick` |
| `view` | `"connections"` | The view at start: `connections`, `threads`, `rules` or `logdawg` |
| `time` | `"relative"` | `relative` (since the session started) or `wall` (clock time) |
| `wrap` | `true` | Wraps long lines in every box; `false` cuts them, and `<` `>` scroll the tabs |
| `scroll` | `0` | The lines `Ctrl+D` and `Ctrl+U` move; 0 is half the box, as in Neovim |
| `hints` | `true` | The key hints in the footer |
| `gap` | `0` | [Blank rows between boxes](#the-gap-between-boxes), 0 to 4; side by side they get 2 × gap + 1 columns |
| `clipboard` | `"auto"` | `osc52`, `native` or `off`; `auto` is OSC 52 over SSH or when there is no clipboard tool, else the system's clipboard |
| `images` | `true` | `false` draws images with half-blocks, as `--no-images` does |
| `fps` | `60` | [Frames drawn a second](#frames-a-second) at most, 10 to 240; a still screen draws none |

### The graph

In `[ui]`:

| Setting | Default | What it does |
|---|---|---|
| `graph` | `"app"` | What it shows at start: `app` (all app traffic) or `requests` (`T` switches) |
| `graph_height` | a quarter of the screen, 8 to 14 | Its rows, up to 40; 0 hides it |
| `graph_style` | `"smooth"` | `smooth`, `curves`, `heavy`, `lines` or `braille` |
| `graph_layout` | `"mirror"` | `mirror`: receiving above the zero line, sending below, each at its own scale. `overlay`: both above, one scale |
| `graph_smoothing` | `1.0` | Seconds the curves are averaged over, 0.5 to 5; longer is calmer, and the live edge trails a little more |

### The list

In `[ui]`:

| Setting | Default | What it does |
|---|---|---|
| `columns` | none | Columns shown besides the default ones: `method`, `host`, `path`, `thread`, `start`, `req-size`, `protocol`, `client` |
| `sort` | `"timeline"` | The order at start: [a column's name](#the-lists-order), with `desc` for the reverse |
| `collapse` | `false` | Starts with repeated calls collapsed |
| `follow` | `true` | Follows new requests, log lines and WebSocket messages while the cursor is on the newest |

### An open request

In `[ui]`:

| Setting | Default | What it does |
|---|---|---|
| `side_by_side` | `140` | From this width on, the detail pane sits beside the list, 100 to 500 |
| `divider` | `55` | The list's share of the width, in percent, 25 to 80 |
| `tab` | `"overview"` | The tab a request opens on: `overview`, `response`, `request`, `call-stack` or `logs` |
| `body_box` | `true` | The body box above the tabs, with the response and request bodies, or a WebSocket's messages; `false` hides it (`B` shows or hides it) |
| `body` | `"response"` | The body box's tab at start: `response` or `request` (`b` switches) |
| `body_height` | `40` | The body box's share of the detail pane, in percent, 15 to 85 |

### Colors

`[colors]` sets any color as `"#rrggbb"`, with both palettes; `[colors.dark]` only with the dark
one, and `[colors.light]` only with the light one:

```toml
[colors]
accent = "#61afef"

[colors.dark]
selection = "#2a4a7f"
```

| Name | Paints |
|---|---|
| `text` `dim` `faint` | text; labels and secondary text; hints and the least important text |
| `accent` | the focused box, links, highlights |
| `selection` | the selected row's background |
| `border` | the borders of boxes without focus (the focused one takes `accent`) |
| `receiving` `sending` `waiting` | received and sent bytes (the graph, timing bars); waiting for the server |
| `ok` `redirect` `client-error` `server-error` | 2xx; 1xx and 3xx; 4xx and warnings; 5xx, failures and errors |
| `marker` | timeline markers |
| `key` `string` `number` `keyword` | JSON keys, form fields and header names; strings; numbers; `true` `false` `null` |
| `tag` `attribute` | XML and HTML tags and attributes |
| `graph-selection` | the selected range on the graph |
| `background` | your terminal's background, for the edges of the graph and the timeline bars ([when to set it](#background)) |
| `search-match` `search-current` `search-current-text` | search matches, the current one, and its text |
| `log-verbose` `log-debug` `log-info` `log-warning` `log-error` `log-assert` | Logdawg's levels: the letter's badge, and the text of warnings, errors and asserts |

On a terminal with 256 or 16 colors each color is drawn as the nearest one it has.

#### Background

traffic-police does not paint this color. Set it only if the graph's sending half or the timeline
bars' left ends show boxes, which means your font lacks the upper- and right-eighth blocks (Menlo
and SF Mono do; Cascadia Code, the Nerd Fonts and Iosevka have them). With it, they are drawn with
the blocks every font has.

### Keys

`[keymap]` takes an action's name (see `:` or `?`), then a key or a list of keys. A key can also be
two, pressed one after the other, with a space between them:

```toml
[keymap]
pause = "p"
copy = ["y", "ctrl+y"]
switch-app = ["A", "ctrl+t a"]   # Ctrl+T, then a
quit = ":q"                      # the default; or keys ("q", "ctrl+c"), or both: ["q", ":q"]
```

After the first of two keys, the footer shows which ones can follow. A key that begins such a pair
does nothing by itself.

The [key guide](keys.md) has what each key does.

### Capture

In `[capture]`:

| Setting | Default | What it does |
|---|---|---|
| `body_cap` | `"10mb"` | Bytes kept of each body |
| `stack_depth` | `64` | Frames kept of each call stack |
| `request_bodies` | `true` | Captures request bodies |
| `response_bodies` | `true` | Captures response bodies |
| `dart` | `true` | Lists what a Flutter app's Dart code requests, in [attach](attach-mode.md#flutter-apps-and-web-pages) and library mode too |
| `webview` | `true` | Lists what the app's [web pages](attach-mode.md#flutter-apps-and-web-pages) request |

### The log

In `[logdawg]`, for [the device's log](logdawg.md):

| Setting | Default | What it does |
|---|---|---|
| `enabled` | `true` | `false`: the log is not read |
| `buffers` | `["main", "system", "crash"]` | logcat's buffers: `main`, `system`, `crash`, `radio`, `kernel` |
| `history` | `"all"` | Lines from before the session started: `"all"` the device has (as Android Studio), or 0 to 100000 |
| `keep` | `"64mb"` | Memory the lines of each attached app may use, `1mb` or more; the oldest go first |
| `filter` | `"package:mine"` | [The filter](logdawg.md#the-filter) at start; `""` shows every line |
| `requests` | `true` | The requests among the lines (`R` shows or hides them) |

### adb

In `[adb]`:

| Setting | Default | What it does |
|---|---|---|
| `server` | `"127.0.0.1:5037"` | The adb server. When it is not set, `ADB_SERVER_SOCKET` and `ANDROID_ADB_SERVER_PORT` count, as adb reads them |
| `path` | the Android SDK's, else the one on PATH | The adb that starts the server when none runs; `doctor` compares versions with it |

### Storage

In `[storage]`:

| Setting | Default | What it does |
|---|---|---|
| `memory` | `"256mb"` | Body bytes kept in memory, of all attached apps together, before the rest goes to disk |
| `spill_dir` | the system's temporary directory | Where that goes (a private directory, removed on exit) |
| `keep_sessions` | `7` | The days an app's session is kept after you last used it, to [go on where you left off](commands.md#when-you-quit): 1 to 365. With `0` nothing is kept when you quit, and what is there already is removed |

### The gap between boxes

`gap` is the space between boxes. A terminal cell is about twice as tall as it is wide, so boxes
side by side get twice as many blank columns as boxes one above the other get rows, and one more:
with `gap = 0` the borders above each other are on neighbouring rows and the borders side by side
one blank column apart, which looks the same; `gap = 1` gives one blank row and three columns.

### The list's order

`sort` takes a column's name as the list's header shows it, in lowercase with `-` for spaces
(`status`, `size`, `time`, `req-size`), as in `sort = "status desc"`; `timeline` is the order the
requests started in. `time` sorts by how long a request took.

### Frames a second

`fps` is the most frames traffic-police draws in a second: 60 unless you set it, from 10 to 240. A
live view is drawn that often, because the clock moves the graph and the bars. A still one, such as
an opened file, is not drawn at all.

How many of the frames you see is up to the terminal and the screen: a 60 Hz screen shows 60 a
second whatever is drawn, and the rest only costs CPU. To see what is drawn, press `:`, type `fps`
and press `Enter` (or start with `TRAFFIC_POLICE_FPS=1`): the footer then shows the frames drawn in
the last second and the time one took.

## Project config

Put a `.traffic-police/project.toml` in your project; traffic-police uses the nearest one at or
above the directory you start it from.

```toml
# the app to watch when no --package is given (the picker is skipped)
package = "com.example.app"
# paths are relative to the directory that contains .traffic-police/
source_roots = ["app/src/main/java", "app/src/main/kotlin", "sdk/src/main/kotlin"]
```

- **`package`** is the app that `traffic-police` (and `tail`, `record`, `export` and `doctor`)
  watches when no `--package` is given.
- **`source_roots`** lets `Enter` on a Call Stack frame open the file at that line in `$VISUAL` or
  `$EDITOR` (VS Code, Cursor, Zed, Sublime Text and Helix get `file:line`; others `+line file`).

The project's [rules](rules.md) live next to it, in `.traffic-police/rules.toml`.
