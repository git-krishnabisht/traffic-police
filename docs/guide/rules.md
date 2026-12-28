# Rules

Rules change what the app receives, with the server left alone: slow a request down, make it fail,
or change a response's status, headers or body.

<p align="center">
  <img src="../images/rules.png" alt="The rule form: the rule's name, the method, host and path it matches, and its actions, which replace pending with captured in the body and delay the response by 1500 ms">
</p>

They work in [library](library-mode.md) and [attach mode](attach-mode.md), on the requests of the
app's Java and Kotlin code. Nothing can change a response of its
[Flutter code or web pages](attach-mode.md#flutter-apps-and-web-pages), in any mode. WebSocket and
gRPC calls pass as they are: rules see only HTTP requests. The demo shows two built-in rules.

## Make a rule

Select a request and press `r`. The rule form opens with a rule that matches it exactly (method,
scheme, host, port, path and its query parameters). Add what it does with `a` (delay, fail, status,
header, body or replace), set the values, and save with `Ctrl+S`.

In the Rules view (`3`), `r` starts an empty one. With no `.traffic-police` directory yet, saving
creates one in the directory you started from.

## Change your rules

The Rules view (`3`) lists them with how often each applied. `Space` turns the selected rule on or
off, `K` and `J` move it (rules apply in order), `Enter` opens it in the form, `E` in `$EDITOR`.

- The form checks every field as you change it, as the file is checked, and says what is wrong next
  to it; a rule with problems is not saved.
- Its last line lists the captured requests the match selects, so a glob or a regex can be tried
  before it is saved.
- Saving changes only that rule's values: comments and the rest of the file stay as they are.

Saved changes, to `rules.toml` or a body file, from the form or an editor, reach the app at once. A
mistake in the file is reported with its line, and the rules that were active stay active. The
footer says how many rules the app runs.

## See what they did

The detail pane shows the response the app received; `o` shows the original. `rule:modified` and
`rule:<id>` [filter](filters.md) for the requests rules changed. `tail --json`, HAR and session
files keep both.

## The file

Rules live in `.traffic-police/rules.toml`, next to [`project.toml`](config.md#project-config) (the
nearest one at or above the directory you start from, or `--project DIR`):

```toml
version = 1

[[rule]]
id = "force-paid"
name = "Force payment captured"

  [rule.match]
  host = "*.example.com"             # a glob: * stays between dots, ** crosses them
  path = "/api/v1/orders/status"

  [[rule.action]]
  type = "replace"                   # in the body's text; gzip and deflate are handled
  find = '"payment":"pending"'
  with = '"payment":"captured"'

[[rule]]
id = "checkout-down"
enabled = false

  [rule.match]
  methods = ["POST"]
  path = "/api/v1/checkout"

  [[rule.action]]
  type = "fail"
  exception = "timeout"              # timeout, io, protocol, unknown_host or connect
```

| Action | Fields | What it does |
|---|---|---|
| `delay` | `ms` | slows the request down |
| `fail` | `exception` | makes it fail, with the exception a real failure throws |
| `status` | `code`, `reason` | changes the status |
| `header` | `op` (add, set or remove) | changes a header |
| `body` | `text`, `base64`, or a `file` in `.traffic-police/` | puts another body in place of the response's |
| `replace` | `find`, `with`, `regex` | changes the body's text |

[PROTOCOL.md §8](../PROTOCOL.md#8-rules) has every field, and exactly what each action does with
OkHttp and HttpURLConnection.

## When they apply

- Rules apply only while traffic-police is connected; when it quits, the app behaves normally again.
  They keep applying while recording is paused.
- A changed response gets `Cache-Control: no-store`, so OkHttp's cache does not keep it after the
  rule is off (`cache_rewrites = true` on a rule allows caching).
- `tail`, `record` and a live `export` apply the rules too, and saved changes reach the app while
  they run; stderr says when the file is read again, and what is wrong with it.

If a rule does nothing, see [Troubleshooting](troubleshooting.md#rules).
