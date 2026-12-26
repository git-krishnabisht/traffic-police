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
traffic-police --mode attach -p com.example.app --follow   # keep watching across restarts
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

With `--follow`, a restarted app is attached again; on Android 11 and newer, from its start.

## What it captures

- OkHttp 3.9 and newer and everything built on it (Retrofit, Coil, ...), and its WebSockets.
- Every HttpURLConnection, with no wrapping.
- gRPC (grpc-java 1.10 and newer): every channel built after the attach, and the calls generated
  stubs make on channels built before it (`--launch` catches them all).

Not captured: an OkHttp whose names a minified (R8) debug build changed (`doctor` shows each hook's
status), and a second OkHttp copy in another class loader.

## What changes in the app

The agent and two small dex files go into the app's `code_cache/traffic-police` (through `run-as`,
which works only for debuggable apps). With `--launch` or `--follow` on Android 11 and newer, a copy
also sits in `code_cache/startup_agents` while traffic-police runs, and is removed when it quits; if
traffic-police is killed, that copy does nothing after 5 minutes, and `doctor` finds it.

The agent stays in the app's process until the process exits. After traffic-police quits it keeps a
replay buffer, [like the library](library-mode.md#what-the-app-keeps-for-later); rules stop applying.

## When something is wrong

```sh
traffic-police doctor --mode attach -p com.example.app
```

This checks the agent, the app's ABI (arm64-v8a, armeabi-v7a and x86_64 are supported), `run-as` and
`code_cache`, what `--launch` can do on the device, startup agents left behind, and the hooks of an
agent that runs. [Troubleshooting](troubleshooting.md) explains the messages.

## The sample app's plain build

This build of the sample app has no traffic-police code:

```sh
cd android && ./gradlew :sample-app:assemblePlain :attach-agent:agentArtifacts
adb -s <serial> install -r sample-app/build/outputs/apk/plain/sample-app-plain.apk
traffic-police -s <serial> --mode attach -p io.trafficpolice.sample.plain --launch
adb -s <serial> shell am start --es run all \
  -n io.trafficpolice.sample.plain/io.trafficpolice.sample.MainActivity
```
