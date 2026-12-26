# Filters

Press `/` in the list to filter the requests. The commands without the UI take the same filters, as
in `traffic-police tail -p com.example.app status:5xx`. (The log has
[its own language](logdawg.md#the-filter).)

| Filter | Matches |
|---|---|
| `login`, `"api/v2 users"` | part of the URL (any case) |
| `/regex/`, `/regex/i` | a regular expression on the URL |
| `method:GET,POST` | the method |
| `status:404`, `status:4xx`, `status:>=400`, `status:failed`, `status:pending` | the status, its class, or the state |
| `grpc:not_found`, `grpc:5`, `grpc:error` | a gRPC call's status, by name or code; `error` is any but OK |
| `host:*.example.com`, `path:/api/**/status` | the host or path (`*` within a segment, `**` across) |
| `type:json`, `thread:worker`, `header:x-request-id`, `header:"x-request-id=abc"` | type, initiating thread, a header by name or value |
| `size>10k`, `time>500ms` | response size, duration |
| `rule:modified`, `rule:<id>`, `is:pinned` | changed by a rule, pinned |
| `body:"sessionId"` | a request or response body contains the text (searched in the background) |

Words must all match; `-` in front of one negates it; quotes keep spaces in a word. Some examples:

| To see | Filter |
|---|---|
| slow calls to one host, without its images | `host:api.example.com time>1s -type:png` |
| error responses, except the 404s | `status:>=400 -status:404` |
| every call that carries an order's id | `body:"ord_4214"` |

The filter holds in the Connection View and in the Thread View. One that does not parse is
underlined where it breaks, and the previous one stays active.
