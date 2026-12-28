# Library mode

A small runtime goes into your app's debug build; release builds get a no-op stand-in. To watch an
app without changing it, use [attach mode](attach-mode.md).

You need a debuggable build and OkHttp 3.9 or newer (older versions are left alone and reported).
The library builds for Android 5.0 (API 21) and newer and is tested on Android 8.0 (API 26) to 17
(API 37). It is plain Java with no dependencies of its own; in a release build `capture-noop` adds a
few small pass-through classes and nothing starts.

## 1. Add the library to the app

It is in traffic-police's own Maven repository, on GitHub Pages. In `settings.gradle.kts`:

```kotlin
dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
        maven("https://git-krishnabisht.github.io/traffic-police/maven") {
            content { includeGroup("io.trafficpolice") }   // nothing else comes from there
        }
    }
}
```

and in the app module's `build.gradle.kts`:

```kotlin
dependencies {
    debugImplementation("io.trafficpolice:capture:0.5.3")
    releaseImplementation("io.trafficpolice:capture-noop:0.5.3")
}
```

Each release publishes the library with its own version number (0.4.0 was the first).

<details>
<summary>To try changes that are not released yet</summary>

Build the library into your local Maven repository instead, and add `mavenLocal()` to the
repositories. That needs JDK 17 or newer and the Android SDK (`ANDROID_HOME`, or `sdk.dir` in
`android/local.properties`):

```sh
cd android
./gradlew publishToMavenLocal
```

This puts `io.trafficpolice:capture`, `capture-noop` and `capture-core` into `~/.m2`.

</details>

## 2. Hook your HTTP clients

### OkHttp

This covers whatever uses your `OkHttpClient`: Retrofit, Coil, Glide's OkHttp integration, ...

```kotlin
val client = OkHttpClient.Builder()
    .addNetworkInterceptor(TrafficPolice.networkInterceptor())
    .eventListenerFactory(TrafficPolice.eventListenerFactory())
    .build()
```

If the client has an event listener factory already, pass it along and it keeps working:
`TrafficPolice.eventListenerFactory(yourFactory)`.

### WebSockets

OkHttp sends a socket's handshake past interceptors, so the socket is opened through traffic-police.
You get the handshake and every message, both ways. In place of
`client.newWebSocket(request, listener)`:

```kotlin
val socket = TrafficPolice.newWebSocket(client, request, listener)
```

### HttpURLConnection

```kotlin
val connection = TrafficPolice.wrap(url.openConnection() as HttpURLConnection)
```

### gRPC

With grpc-java 1.21 and newer, on any transport. Add the interceptor to each channel, first, so it
sees what your other interceptors add:

```kotlin
val channel = OkHttpChannelBuilder.forAddress(host, port)
    .intercept(TrafficPolice.grpcInterceptor())
    .build()
```

`ManagedChannelBuilder`, `AndroidChannelBuilder` and `Grpc.newChannelBuilder` work the same way.

Each call is one row (`POST https://host/package.Service/Method`, type `grpc`): its messages as the
bodies (decoded as protobuf, one message after another), its status in the Status column (`OK`,
`NOT_FOUND`, …), and its trailers at the end of the Response tab. `grpc:not_found` or `grpc:error`
[filters](filters.md) by status.

### Apps with more than one process

Capture starts by itself in the app's main process. Apps with more processes
(`android:process=":sync"`) call `TrafficPolice.start(context)` in `Application.onCreate` to capture
those too.

## 3. Run traffic-police

```sh
traffic-police                          # choose the device, then the app process
traffic-police -p com.example.app       # the app's main process, on the only device
```

[Commands](commands.md#choose-the-device-and-the-app) has the other ways to choose an app, and
what the header says while you watch it.

## What you see

Every OkHttp request that reaches the network, with:

- the headers as sent on the wire, including the ones OkHttp adds;
- the bodies as transferred. gzip, brotli and zstd are decoded for display; of a body longer than
  32 MB decoded, or of more than a million lines, the start is shown, and `w` saves all of it;
- one row per network attempt: a redirect is two rows, the second marked `↪`;
- the timing phases, and the thread and call stack that made the call.

Also the HttpURLConnection connections you wrap, and the WebSockets you open with
`TrafficPolice.newWebSocket`: a `ws` row, whose messages are listed
[in the Response tab and the body box](keys.md#a-websockets-messages).
What the app's Flutter code and its web pages request is listed too, with nothing to add to the app:
[Flutter apps and web pages](attach-mode.md#flutter-apps-and-web-pages).

**Not captured in library mode:** responses OkHttp serves from its cache (they never reach the
network), other HTTP stacks (Cronet, Ktor engines other than OkHttp, ...), gRPC channels without the
interceptor, and the HttpURLConnection connections and WebSockets you do not open through
traffic-police. [Attach mode](attach-mode.md) hooks every HttpURLConnection and every OkHttp
WebSocket instead.

## What the app keeps for later

So that traffic-police can show what the app did before it connected, the runtime keeps the app's
last 1,000 requests, in at most 32 MB of memory (with their headers, stacks and bodies), from the
start, whether traffic-police connects or not. It takes no more than a quarter of the memory Android
gives the app, and gives it back before the app runs out.

An app can keep less (or more), first thing in `Application.onCreate` (in other processes, before
`TrafficPolice.start`):

```kotlin
TrafficPolice.buffer(200, 4L * 1024 * 1024)   // the last 200 requests, in at most 4 MB
```

`buffer(0, 0)` keeps none. That changes only what is there when traffic-police connects; while it is
connected, everything is shown as always. In `capture-noop`, `buffer` does nothing.

## The sample app

The sample app in `android/sample-app` exercises every capture path (Retrofit suspend calls, OkHttp
`execute` and `enqueue`, HttpURLConnection, streaming, a 5 MB download, a multipart upload, a
redirect, errors, a timeout, a cancelled call, HTTPS, an unknown host, a WebSocket, gRPC calls to a
gRPC server in the app, a second process) against servers inside the app, so it needs no network:

```sh
cd android && ./gradlew :sample-app:assembleDebug
adb -s <serial> install -r sample-app/build/outputs/apk/debug/sample-app-debug.apk
traffic-police -s <serial> -p io.trafficpolice.sample --launch
adb -s <serial> shell am start -n io.trafficpolice.sample/.MainActivity --es run all
```

Other `--es run` values: `poll` (a status poll every 1.5 s), `overhead` (measures what capture costs
per request, in logcat), `security` (checks that another uid is refused).
