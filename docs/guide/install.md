# Install

## With the installer

macOS (Apple silicon) and Linux (x86_64):

```sh
curl -fsSL https://raw.githubusercontent.com/git-krishnabisht/traffic-police/master/install.sh | sh
```

Windows (x86_64), in PowerShell:

```powershell
irm https://raw.githubusercontent.com/git-krishnabisht/traffic-police/master/install.ps1 | iex
```

Open a new terminal afterwards. To update, run the same command again.

What the installer does:

1. It takes the binary for your system from the latest
   [release](https://github.com/git-krishnabisht/traffic-police/releases) and checks it against the
   release's `SHA256SUMS.txt`.
2. It puts the binary in `~/.local/bin` (on Windows `%LOCALAPPDATA%\Programs\traffic-police`). That
   needs no sudo and no administrator.
3. It adds that folder to your PATH when it is not there yet: a line in your shell's startup file,
   marked with a comment (on Windows, your user PATH).
4. It says where it found your adb (Android Studio's SDK, or PATH), or how to get it. It does not
   install adb.

To uninstall, delete the binary, and take the folder off your PATH.

### Options

| To | macOS and Linux | Windows |
|---|---|---|
| install a certain release | `--version v0.4.0` | `$env:TRAFFIC_POLICE_VERSION = 'v0.4.0'` |
| use another folder | `--dir DIR` | `$env:TRAFFIC_POLICE_INSTALL_DIR = 'DIR'` |
| leave PATH alone | `--no-modify-path` | `$env:TRAFFIC_POLICE_NO_MODIFY_PATH = '1'` |

On macOS and Linux the options go after `sh -s --`:

```sh
curl -fsSL https://raw.githubusercontent.com/git-krishnabisht/traffic-police/master/install.sh \
  | sh -s -- --version v0.4.0
```

On Windows, set the variables first, then run the command.

## What you need

- **adb** (Android SDK platform-tools), to watch a device or an emulator. traffic-police talks to
  the adb server, and starts it if it is not running.
- **A terminal of at least 100 columns by 30 rows.** traffic-police works on macOS, Linux and
  Windows Terminal, including inside tmux and over SSH.
- **On Linux, glibc 2.34 or newer** (RHEL 9, Ubuntu 22.04, Debian 12, Fedora 35 and later).

Intel Macs and Linux on ARM have no build yet: [build from source](#build-from-source).

The binary has the [attach mode](attach-mode.md) agent built in.

## Download it yourself

Take the binary for your system from the
[releases page](https://github.com/git-krishnabisht/traffic-police/releases). The binaries are not
code-signed:

```sh
chmod +x traffic-police-macos-arm64                          # make it executable
xattr -d com.apple.quarantine traffic-police-macos-arm64     # macOS only
mv traffic-police-macos-arm64 /usr/local/bin/traffic-police  # or anywhere on your PATH
```

The second line lets macOS run a downloaded file from an unidentified developer. Windows may warn
that the publisher is unknown. `SHA256SUMS.txt` on the releases page has the checksums.

## Build from source

You need Rust through rustup; the toolchain is pinned in `host/rust-toolchain.toml` (1.98.1).

```sh
cd host
cargo build --release
./target/release/traffic-police --help
```

If you do not have Rust yet, install it once:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Then open a new terminal (or run `source "$HOME/.cargo/env"`) so the shell can find cargo; otherwise
zsh says "command not found: cargo". If cargo says the pinned toolchain is missing:

```sh
rustup toolchain install 1.98.1 --component clippy rustfmt
```

### The attach mode agent

For [attach mode](attach-mode.md), build the agent too. It needs JDK 17 or newer and the Android SDK
with the NDK 28.2 and CMake 3.22.1 (Android Studio's SDK Manager, SDK Tools tab):

```sh
cd android
./gradlew :attach-agent:agentArtifacts        # into android/attach-agent/build/outputs/agent
```

To put the agent inside the binary, so that it works anywhere (optional):

```sh
cd ../host
TRAFFIC_POLICE_EMBED_AGENT=1 cargo build --release
```

A binary built without `TRAFFIC_POLICE_EMBED_AGENT` finds the agent in the source tree it was built
from (or give `--agent-dir`).
