# Flutter mode

A Flutter app's own HTTP traffic (dart:io: package:http, dio, `NetworkImage`, …) does not go through
OkHttp or HttpURLConnection, so library and attach mode do not see it. Flutter mode reads it from
the app's Dart VM service, the way DevTools' Network page does: no library, no agent, any debug or
profile build of Flutter 3.22 (Dart 3.4) or newer.

```sh
traffic-police --mode flutter -p com.example.app            # the running app
traffic-police --mode flutter -p com.example.app --launch   # start it first
traffic-police tail --mode flutter -p com.example.app --json
```

## How it connects

The app logs its VM service's address when it starts. When that line has left the device's log (on a
busy phone within a minute), traffic-police asks the app itself, as a debugger would; only while
another debugger is attached to the app's Java side can it not answer, and then the app has to be
restarted.

traffic-police connects over adb and turns dart:io's HTTP logging on. An app that a Flutter tool
runs (`flutter run`, an IDE) works too: traffic-police connects through the tool's DDS.

## What you see

- A request appears once dart:io has sent it, with its body when it ends. Bodies are as the app read
  them (decompressed, while the headers still say `gzip`).
- Each row's thread is its isolate.
- dart:io records only after it is asked to, so requests made before traffic-police connected are
  missing. It keeps what it recorded in the app's memory, and a second session shows those again.
- When traffic-police quits, logging is turned off again where it was off.

`Space` turns dart:io's recording off: requests made meanwhile are not recorded.

## What it cannot do

- **[Rules](rules.md):** the VM service cannot change a response.
- **gRPC and dio's HTTP/2 adapter:** they use sockets directly, so they are not captured.
- **Some details:** the call stack (Dart does not report it), TLS details, and the order of headers
  with different names (dart:io keeps them in a hash map).
- **Anything on the Java side:** watch that with [library](library-mode.md) or
  [attach mode](attach-mode.md).

## When something is wrong

```sh
traffic-police doctor --mode flutter -p com.example.app
```

This finds the app's VM service the same way and says whether its requests can be read, or what is
in the way.
