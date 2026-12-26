# Development

[Build from source](guide/install.md#build-from-source) says what to install first.
[ARCHITECTURE.md](ARCHITECTURE.md) explains how the parts work together, and
[PROTOCOL.md](PROTOCOL.md) what the device and the program say to each other.

## The host program

```sh
cd host

# unit, behavior, conformance and fake-adb tests, 65 UI snapshots
cargo test
# after an intended UI change; review the snapshot diff
INSTA_UPDATE=always cargo test -p traffic-police-tui

# frame time at 50,000 requests, and ingest speed
cargo test --release -p traffic-police-tui --test perf -- --ignored --nocapture
cargo test --release -p traffic-police-core --test ingest -- --ignored --nocapture

# fuzzing (cargo install cargo-fuzz; cargo fuzz list)
(cd fuzz && cargo +nightly fuzz run device_stream)
```

To try the UI and the commands without a device:

```sh
# print one frame as text
cargo run -- demo --dump-frame 140x40@12 --keys 'g<Enter>l'
# the footer shows the frames drawn a second and the time one takes
TRAFFIC_POLICE_FPS=1 cargo run --release -- demo
# the commands without the UI, on the demo app (hidden --demo)
cargo run -- tail --demo --duration 5s --json
```

With a device, this drives the sample app through every scenario, in both processes, with a kill and
a relaunch; in attach mode also `--follow` from the start and `--launch`. The sample app's debug and
plain builds must be installed, and the agent built:

```sh
TP_E2E_SERIAL=emulator-5554 \
  cargo test -p traffic-police-backends --test device_e2e -- --ignored --nocapture
```

## The Android side

```sh
cd android

# JVM tests against eight OkHttp versions, 3.9 to 5.5 (and the OkHttp 3.9 API check)
./gradlew :capture-core:check
# the library's tests on a device or emulator (all connected ones; ANDROID_SERIAL picks one)
./gradlew :capture:connectedDebugAndroidTest
# what capture costs per request on the JVM
./gradlew :capture-core:benchmarkOverhead

# the attach mode agent (JVMTI .so per ABI, boot and runtime dex)
./gradlew :attach-agent:agentArtifacts
# the sample app; its other builds are below
./gradlew :sample-app:assembleDebug
# the artifacts in android/build/repo, not ~/.m2
./gradlew publishAllPublicationsToBuildRepository
```

| The sample app's build | What it is |
|---|---|
| `assembleDebug` | with `capture` |
| `assembleRelease` | minified, with `capture-noop` |
| `assembleNondebuggable` | the same as release, with `capture` |
| `assemblePlain` | no traffic-police code, for attach mode |

## The installer

```sh
# install.sh's progress count while the download's parts come and go
sh tests/install_progress.sh
```

## Protocol golden files

The golden files in `testdata/protocol/v1` are shared by both sides and rewritten only on purpose:

```sh
# the device side
(cd android && ./gradlew :capture-core:updateProtocolGoldens)
# the host side
(cd host && cargo test -p traffic-police-proto --test goldens -- --ignored update_goldens)
```

## Releases

Tag `vX.Y.Z` with notes in `docs/releases/vX.Y.Z.md`, and push the tag. The release workflow builds
the binaries (agent built in, `cargo build --profile dist`: whole-program LTO), their checksums and
`THIRD-PARTY-LICENSES.txt` (`python3 host/scripts/third_party_licenses.py`), and publishes them. Run
it by hand first to try the build without publishing.
