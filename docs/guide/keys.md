# Keys

The keys that work where you are stand at the bottom of the screen, `?` lists all of them, and `:`
runs any command by its name. [Every key can be changed](#change-the-keys).

**On this page:** [Move](#move) · [Views](#views) · [The list](#the-list) · [The graph](#the-graph)
· [An open request](#an-open-request) · [Bodies](#bodies) · [Select text](#select-text)
· [Copy, save and export](#copy-save-and-export) · [Compare](#compare) · [Rules](#rules)
· [The rule form](#the-rule-form) · [Session](#session) · [The mouse](#the-mouse)

## Move

| Key | What it does |
|---|---|
| `↑` `↓` or `j` `k` | up and down |
| `g` `G` | top and bottom |
| `PgUp` `PgDn` | a page |
| `Ctrl+U` (or `Ctrl+P`) `Ctrl+D` | half a page up and down, the view and the cursor together as in Neovim (`[ui] scroll` sets how far) |
| `Tab` `Shift+Tab` | to the next and the previous box: graph, list, detail |
| `Enter` | opens what the cursor is on |
| `Esc` | closes, cancels or clears, one step back |

## Views

| Key | What it does |
|---|---|
| `1` | Connection View: the requests, in a list |
| `2` | Thread View: the requests, by the thread that made them |
| `3` | [Rules](rules.md) |
| `4` | [Logdawg](logdawg.md), the device's log. Its page has its keys |

## The list

New requests are followed while the cursor is on the newest. `G` (or `End`, `Ctrl+G`) goes back to
it and follows again, also with a request open.

| Key | What it does |
|---|---|
| `/` | the filter bar ([the language](filters.md)) |
| `m` | pins a request; `is:pinned` lists the pins |
| `c` | collapses repeated calls |
| `s` `S` | sorts by the next column; reverses the sort |
| `C` | chooses the columns |

## The graph

What the app receives is above the zero line, and what it sends below, each half scaled to its own
peak.

| Key | What it does |
|---|---|
| `Space` | pauses recording, or goes on |
| `F` | freezes the view; the capture continues |
| `L` | back to live |
| `+` `-` `0` | zoom in, zoom out, reset the zoom |
| `v` | selects a time range (`v` or `Enter` again to apply). In an open request it [selects text](#select-text) |
| `←` `→` | move in time, when the graph has the focus |
| `T` | the whole app's traffic, or the captured requests |
| `t` | time since the start, or the wall clock |
| `:` layout | both halves above the line, on one shared scale, or back |
| `:` style | solid areas, braille curves or step lines |

## An open request

| Key | What it does |
|---|---|
| `h` `l` or `←` `→` | switch tabs: Overview, Response, Request, Call Stack, Logs |
| `/` | searches the tab; `n` `N` go to the next and the previous match |
| `p` | the body parsed, or its source; a WebSocket's messages in pretty format, or on one row each |
| `o` | the original response, or the one a rule changed |
| `Enter` on a header or a JSON value | copies it, decodes a JWT, base64 or URL encoding, or filters by it |
| `Enter` on a token in the Overview | decodes the JWT. The Overview lists them with their expiry |
| `Enter` in the Call Stack | expands a group of framework frames, or opens `$EDITOR` at the line of an app frame (this needs [source roots](config.md#project-config)) |

### The body box

The box above the tabs shows the response body and, on its second tab, the request body. `Shift+Tab`
from the tabs (or `Tab` from the list, or a click) goes there.

| Key | What it does |
|---|---|
| `h` `l` (or `←` `→`, `b`, a click on a tab) | switch between the two bodies |
| `j` `k`, `Ctrl+D` `Ctrl+U` | move, by a line or by half a page |
| `Enter` | folds or unfolds, or opens the value menu on a single value |
| `[` `]` | fold or unfold all |
| `B` | hides the box, whose room the tabs take, and shows it again; `[ui] body_box = false` starts without it |

### A WebSocket's messages

The Response tab and the body box list them, sent (`↑`) and received (`↓`). New ones are followed
while the cursor is on the newest.

| Key | What it does |
|---|---|
| `G` | goes to the newest message, and follows new ones again |
| `g` | goes to the headers (in the body box, to the first message) |
| `p` | shows JSON in pretty format, also behind a prefix like Socket.IO's `42/chat,`; again: one row each |
| `Enter` | opens the message, in pretty format; there `p` shows it as it was sent, and `Y` copies all of it |
| `v` | puts a block cursor on the message, to [select a part of it](#select-text) |

The filter `type:ws` lists the sockets only.

## Bodies

| Key | What it does |
|---|---|
| `Enter` | folds or unfolds JSON |
| `[` `]` | fold all, unfold all |
| <code>&#124;</code> | a jq filter; an empty one clears it |
| `<` `>` | scroll sideways, with `[ui] wrap = false`, which cuts long lines. By default they wrap, in every box |

## Select text

A block cursor goes through a text as Neovim's does, selects a part of it, and copies that. An opened
message, a decoded value and an opened line of the log have it from the start. In the tabs of a request
and in the body box, where `h` and `l` switch tabs, `v` puts it on the row you are on, and `Esc` takes
it away again. While it is there, new messages do not move the text.

| Key | What it does |
|---|---|
| `h` `j` `k` `l`, `w` `b` `e` (`W` `B` `E`), `0` `^` `$`, `g` `G`, `%`, `f` `t` `F` `T` with `;` `,`, `H` `M` `L` | move, also with a count (`3w`) |
| `v` `V` `Ctrl+V` | select characters, whole lines, or a block; in a tab `V` and `Ctrl+V` start at once |
| `iw`, `i"`, `i{`, `i[` … (`a` for what is around it too) | select a word, what is in quotes, or in brackets |
| `o` | goes to the other end of the selection |
| `y` | copies the selection; without one, what the next keys go over: `yy` the line, `yw`, `y$`, `yi"`, `yi{` |
| `Y` | copies all: the message, the body, the value |
| `Enter` | copies the selection; without one it does what it does without the cursor |
| `Esc` | ends the selection, then the cursor (or closes the message) |

What is copied is the text itself, not how it is drawn: a line that wraps is one line, a folded object
comes with what is in it, and a line that the list cuts comes whole.

## Copy, save and export

| Key | What it does |
|---|---|
| `y` | copies: as cURL, the URL, the headers, one header, a body, the JSON value at the cursor |
| `w` | saves a body to a file |
| `e` | exports: HAR (all, the listed or the selected requests), or a [session file](commands.md#session-and-har-files) |

## Compare

`d` marks a request (◆), and `d` on another compares the two: request and status lines, headers, and
bodies (JSON with its keys sorted).

| Key | What it does |
|---|---|
| `n` `N` | step through the changes |
| `s` | the headers in order, or as sets |
| `y` | copies the diff |

## Rules

| Key | What it does |
|---|---|
| `r` on a request | a new rule that matches it, in the rule form |

In the [Rules](rules.md) view (`3`):

| Key | What it does |
|---|---|
| `Space` | turns the rule on or off |
| `Enter` | edits it in the form |
| `r` (or `a`) | a new rule |
| `K` `J` | move the rule up or down; rules apply in order |
| `E` | edits `rules.toml` in `$EDITOR` |

## The rule form

| Key | What it does |
|---|---|
| `↑` `↓` (or `Tab`) | go from line to line |
| `Enter` | types into a field (`Enter` keeps it, `Esc` puts back what was there), turns a yes/no line, or steps a choice |
| `←` `→` | step a choice; `Space` ticks a method |
| `a` | adds an action |
| `Delete` or `Backspace` | removes the action or the query parameter |
| `K` `J` | move an action |
| `Ctrl+S` | saves |
| `Esc` | leaves, asking when something changed |
| `E` | opens `$EDITOR` |

The form's last line lists the captured requests that the rule's match selects.

## Session

| Key | What it does |
|---|---|
| `:` | the command palette: every command by name, and the graph's styles and layouts |
| `Ctrl+T` then `l` (or `:apps`) | lists the [apps](commands.md#several-apps-at-once): go to an attached one, and it is as you left it, or attach another that runs |
| `A` (or `:app`) | attaches [another app](commands.md#several-apps-at-once), beside the ones that are attached |
| `x` | clears the session (asks first), also what is [kept of it](commands.md#when-you-quit) |
| `?` | help |
| `:q` `Enter` | quits, as in Neovim (`:q!`, `:qa`, `:wq` and `:x` too), also in the device and app pickers. The next time, an app goes on [where you left off](commands.md#when-you-quit) |

## The mouse

- **Click** a row, a tab or a column's title (the list sorts by it), and double-click a row to open
  it. The box you click gets the focus. In a menu, a click chooses; a click beside it closes it.
- **The wheel** scrolls. On the graph it zooms, around what it points at once you have gone back in
  time, and `Shift`+wheel moves in time.
- **Drag** over the text of an open request to select it (`y` copies it), on the graph to select a range,
  and the border between two boxes to resize them. With the cursor in a text, a double-click selects the
  word.

A click or a turn of the wheel up stops a list from following new rows, and one more turn down at
its end follows them again.

## Change the keys

Every key can be changed under `[keymap]` in the [config](config.md#config), also those in menus,
the palette and the pickers. The layout, the colors and the borders can be changed there too.

`quit` sets what quits: `quit = "q"` (as up to 0.3.1), both (`["q", ":q"]`), or any key, `"ctrl+c"`
too. A key that does not quit (`q`, `Ctrl+C`) says what does.
