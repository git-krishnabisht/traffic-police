# Attach mode

No library and no code changes: traffic-police puts a small agent into the running app (a JVMTI
agent, the way Android Studio's inspectors get in) and captures what
[library mode](library-mode.md#what-you-see) captures, including the requests of OkHttp clients the
app built before you attached.

It works with any debuggable build (a debug build, or `android:debuggable`) on Android 8.0 (API 26)
or newer. The installed program has the agent built in; if you built traffic-police yourself, see
[the attach mode agent](install.md#the-attach-mode-agent).

```sh
traffic-police                                             # pick the app
traffic-police --mode attach -p com.example.app            # attach to the running app
traffic-police --mode attach -p com.example.app --launch   # restart it: start-up requests too
traffic-police tail --mode attach -p com.example.app       # the commands without the UI too
```

In the picker, the apps marked `○` do not have the library: `Enter` attaches to them.

## Start-up requests

`--launch` stops the app if it runs and starts it with the agent loading first, so the requests it
makes while starting are captured. How well that works depends on the Android version:

| Android | What `--launch` does |
|---|---|
| 11 or newer | A startup agent captures from the app's start |
| 10 | `am start --attach-agent` captures from the app's start |
| 8.1 and 9 | The same as on 10, best effort |
| 8.0 | It cannot load an agent at start: traffic-police attaches right after, and the app's first requests may be missed |

When the app exits and is opened again, the agent is attached again by itself; on Android 11 and
newer from the app's start, so nothing is missed. (`tail`, `record` and `export` do so with
`--follow`.)

## What it captures

- OkHttp 3.9 and newer and everything built on it (Retrofit, Coil, ...), and its WebSockets.
- Every HttpURLConnection, with no wrapping.
- gRPC (grpc-java 1.10 and newer): every channel built after the attach, and the calls generated
  stubs make on channels built before it (`--launch` catches them all).
- What the app's Flutter code and its web pages request: [see below](#flutter-apps-and-web-pages).

Not captured: an OkHttp whose names a minified (R8) debug build changed (`doctor` shows each hook's
status), a second OkHttp copy in another class loader, Cronet, and native code with sockets of its
own.

## Flutter apps and web pages

The requests of Flutter code and of web pages do not go through the Java code that the agent hooks.
traffic-police reads them beside it, where their own developer tools do, and lists them with the
others. The header says what is read: `attach · Dart · WebView`.

| | What is listed | What it needs |
|---|---|---|
| **Flutter** | what goes through `dart:io`: package:http, dio, `NetworkImage`, … | a debug or profile build of Flutter 3.22 or newer |
| **Web pages** | what a page in a WebView loads and its scripts fetch, and its WebSockets | WebView 113 or newer. With 91 to 112, the app also has to call `WebView.setWebContentsDebuggingEnabled(true)` |

You turn nothing on, and [library mode](library-mode.md) has them too. A few things differ from the
app's other requests:

- [Rules](rules.md) do not change them.
- Those from before traffic-police connected are missing, and those made while it was closed.
- A Flutter request has no call stack. A page's request has the one of its script.
- Of a WebSocket that Flutter code opens only the handshake is listed: dart:io does not tell the
  messages. A page's WebSocket has them all; one that the page opened before traffic-police was there
  is listed with its next message, as `(start not captured)`.
- What a page gets from its cache, a service worker or the app itself (`shouldInterceptRequest`) is
  not listed, because it does not go over the network.
- The video and audio of a call (WebRTC) are not HTTP. The graph counts their bytes, and the list
  has only the requests around the call.

When one of the two cannot be read, the footer says so (`tail` and `record` do on stderr), and
`doctor` says why.
[`[capture]` `dart` and `webview`](config.md#capture) leave them out.

## What changes in the app

The agent and two small dex files go into the app's `code_cache/traffic-police` (through `run-as`,
which works only for debuggable apps). On Android 11 and newer, a copy also sits in
`code_cache/startup_agents` while the app is attached, for its next start. It is removed when you
detach the app or quit; if traffic-police is killed, that copy does nothing after 5 minutes, and
`doctor` finds it.

The agent stays in the app's process until the process exits. After traffic-police quits it keeps a
replay buffer, [like the library](library-mode.md#what-the-app-keeps-for-later); rules stop applying.

## When something is wrong

```sh
traffic-police doctor --mode attach -p com.example.app
```

This checks the agent, the app's ABI (arm64-v8a, armeabi-v7a and x86_64 are supported), `run-as` and
`code_cache`, what `--launch` can do on the device, startup agents left behind, the hooks of an
agent that runs, and whether the app's Flutter requests and web pages can be read.
[Troubleshooting](troubleshooting.md) explains the messages.

## The sample app's plain build

This build of the sample app has no traffic-police code:

```sh
cd android && ./gradlew :sample-app:assemblePlain :attach-agent:agentArtifacts
adb -s <serial> install -r sample-app/build/outputs/apk/plain/sample-app-plain.apk
traffic-police -s <serial> --mode attach -p io.trafficpolice.sample.plain --launch
adb -s <serial> shell am start --es run all \
  -n io.trafficpolice.sample.plain/io.trafficpolice.sample.MainActivity
```
