# Troubleshooting

Start with `doctor`. It checks adb, the config, the device, the app and its capture runtime, and
prints a fix for each failure (add `--mode attach` or `--mode flutter` if you use one):

```sh
traffic-police doctor -p com.example.app
```

**On this page:** [Nothing appears](#nothing-appears) · [Attach mode](#attach-mode) ·
[Devices](#devices) · [Android Studio](#android-studio) · [Rules](#rules) ·
[The screen](#the-screen) · [The log file](#the-log-file)

## Nothing appears

- **WAITING "waiting for com.example.app on ...":** the app is not running, or this build has no
  traffic-police library (then use `--mode attach`). On the device, `adb logcat -s TrafficPolice`
  shows `capturing in <process>; socket @traffic-police_...` when capture starts, or why it did not
  (`... is not debuggable`).
- **WAITING "frozen by Android in the background":** Android 11 and later freeze apps cached in the
  background; they run no code, so capture cannot answer until the app runs again. Open it, and
  capture starts, or goes on. On a test device you can turn freezing off in Developer options
  ("Suspend execution for cached apps"; the name varies between versions).
- **WAITING "com.example.app runs again as a build without the traffic-police library":** the app
  you opened again is another build than the one that was captured. Install the one that has the
  library, or start with `--mode attach`.
- **DETACHED "another traffic-police took over":** a second traffic-police connected to the same
  process. Pick the app again (`A`) to take it back.
- **"not kept when you quit: another traffic-police has this app's session":** two of them watch the
  same app, and the first one has [what is kept of it](commands.md#when-you-quit). Quit that one, and
  start this one again. Any other reason there comes from the disk: it is full, say, or the folder
  cannot be written.
- **The graph moves, but the list is empty:** the graph counts every byte of the app, also what goes
  past the HTTP clients that can be read. The list then says how much that is, and why when it is
  known. `doctor` looks at each part of the app.
- **`⚠ webview not debuggable` in the footer:** the app does not let its web pages be read. WebView
  113 and newer does by itself in a debuggable app, unless the app calls
  `WebView.setWebContentsDebuggingEnabled(false)`; with an older one, the app has to call it with
  `true`.
- **`⚠ webview too old` in the footer:** web pages are read from WebView 91 on. Update Android System
  WebView on the device. An emulator without the Play Store keeps the one that its image has.
- **`⚠ flutter not read` in the footer:** the app has Flutter in it whose requests cannot be read,
  because it is older than 3.22 or built for release, for example. `doctor` says why.
- **Some requests are missing:** each mode's page lists what it does not capture
  ([library](library-mode.md#what-you-see), [attach](attach-mode.md#what-it-captures),
  [Flutter](flutter-mode.md#what-it-cannot-do)). No mode sees Cronet or native sockets.

## Attach mode

- **FAILED "... is not debuggable (run-as refused)":** attach mode works only with debuggable
  builds. A release build cannot be attached to, and neither can apps on a device where `run-as` is
  disabled.
- **WAITING "... is starting…" or "unlock the device":** after a restart Android keeps the apps' files
  locked until it is ready and you have unlocked the device once. Then it goes on by itself.
- **FAILED "the agent did not start in ...":** the reason after the colon comes from the app's log
  (`adb logcat --pid=<pid>` shows all of it). An agent stays in a process until it exits, so restart
  the app (or use `--launch`) before trying again.
- **WAITING "the agent was sent to ... but has not opened its socket":** the agent loads on the
  app's main thread, so a busy or stopped main thread (a long task, or a debugger waiting) delays
  it; capture starts once it runs. **"the agent loaded with ..."** is the same for an app that was
  started with it: on a slow device it can take several seconds.
- **"attach mode needs the agent, and this build has none":** build it (see
  [the attach mode agent](install.md#the-attach-mode-agent)), or give `--agent-dir`.

## Devices

- **"2 devices connected; choose one with --serial":** use a serial from `adb devices`.
- **A device shows "unauthorized":** accept the USB debugging prompt on the device.
- **A device whose shell may not read `/proc/net/unix`:** traffic-police then finds the capture
  runtime by its socket name (from the package and the process id) instead; `doctor` says when it
  does.

## Android Studio

- **Android Studio is open too:** fine. traffic-police creates its own adb forwards and removes only
  those (and ones left behind by a traffic-police that was killed); Android Studio's are never
  touched.
- **"Android Studio's Network Inspector also watches this app":** both inspectors see every request,
  and Studio's rules may change a response before or after ours. Close Studio's Network Inspector to
  be sure what you see is the app's own traffic.

## Rules

- **A rule does nothing:** the Rules view's footer says how many rules the app runs, and a rule the
  app refused shows why. Rules match the request as it is sent: the path is URL-encoded, and `*` in
  a host stops at dots (`*.example.com` does not match `example.com`).
- **The app crashes when a rule makes a request fail:** the app gets the exception a real network
  failure throws, so code that does not handle it would crash on a real failure too.

## The screen

- **"terminal too small":** make the window at least 100×30.
- **Images look blocky:** half-blocks are the fallback. Inside tmux they are the default, because
  probing for terminal graphics turns on tmux's `allow-passthrough`; set `TRAFFIC_POLICE_IMAGES=auto`
  to probe anyway.
- **No colors, or wrong colors:** `NO_COLOR` switches to a monochrome theme; set
  `COLORTERM=truecolor` if your terminal supports 24-bit color but does not advertise it.
- **The UI lags in a slow terminal or over SSH, or uses more CPU than you like:** lower
  [`[ui] fps`](config.md#frames-a-second) (10 is the least), so fewer frames are drawn and sent.
- **Copy does nothing inside tmux:** tmux passes OSC 52 on only with `set -g set-clipboard on`.
  `[ui] clipboard = "native"` uses pbcopy, wl-copy, xclip or xsel instead.

## The log file

traffic-police writes its own log to `~/.local/state/traffic-police/traffic-police.log` (or
`$XDG_STATE_HOME`; `%LOCALAPPDATA%\traffic-police` on Windows). `TRAFFIC_POLICE_LOG=debug` logs more.
