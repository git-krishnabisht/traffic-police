//! A client for the adb server's smart-socket protocol (PROTOCOL.md Appendix A, verified in
//! docs/research/04-adb-protocol.md). One request per TCP connection, a timeout on every request,
//! devices addressed by transport id, and never anything that disturbs other adb users: no
//! `kill-server`, no `killforward-all`, only forwards we created are removed.

pub mod apps;
pub mod devices;
mod jdwp;
pub mod logcat;
pub mod pb;
pub mod sockets;
mod sync;

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

pub use apps::AppProcess;
pub use devices::{Device, TransportId};
pub use jdwp::StaticString;
pub use sockets::{PREFIX, RuntimeSocket, package_part, socket_name};

/// How long [`Adb::probe_abstract`] waits for a socket to speak or close.
const PROBE_WAIT: Duration = Duration::from_millis(1500);

#[derive(Debug, thiserror::Error)]
pub enum AdbError {
    #[error("the adb server is not running at {0} (start it with `adb start-server`)")]
    NoServer(String),
    /// A `FAIL` reply; the message may be empty (e.g. forward to a device that went away).
    #[error("adb: {}", if .0.is_empty() { "device not found or not online" } else { .0.as_str() })]
    Fail(String),
    #[error("adb protocol error: {0}")]
    Protocol(String),
    #[error("adb request timed out: {0}")]
    Timeout(String),
    /// A file the device's shell may not read, with what the shell said.
    #[error("{0}")]
    Unreadable(String),
    /// A shell command's stream ended before its exit code: the device went away, or its adbd
    /// dropped it. What the command did, and whether its output is whole, is not known.
    #[error("the device cut a command off before it ended")]
    Cut,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, AdbError>;

/// The latest device list from [`Adb::watch_devices`]: `None` until the first one arrives,
/// `Err` while the adb server cannot be reached.
pub type DeviceList = Option<std::result::Result<Vec<Device>, String>>;

/// Output of a `shell,v2` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Exit code (128 + signal).
    pub exit: u8,
}

impl ShellOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Where the adb server listens, how long requests may take, and which adb binary starts a
/// server when none runs.
#[derive(Debug, Clone)]
pub struct Adb {
    host: String,
    port: u16,
    timeout: Duration,
    binary: Option<std::path::PathBuf>,
}

impl Default for Adb {
    fn default() -> Self {
        Adb::from_env()
    }
}

impl Adb {
    /// From `ADB_SERVER_SOCKET` (`tcp:<host>:<port>`), else `ANDROID_ADB_SERVER_ADDRESS` and
    /// `ANDROID_ADB_SERVER_PORT`, else `127.0.0.1:5037` (as the adb CLI does).
    pub fn from_env() -> Adb {
        let mut host = std::env::var("ANDROID_ADB_SERVER_ADDRESS").unwrap_or_else(|_| "127.0.0.1".into());
        let mut port = std::env::var("ANDROID_ADB_SERVER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(5037);
        if let Ok(spec) = std::env::var("ADB_SERVER_SOCKET")
            && let Some(rest) = spec.strip_prefix("tcp:")
            && let Some((h, p)) = rest.rsplit_once(':')
            && let Ok(p) = p.parse()
        {
            host = h.to_string();
            port = p;
        }
        Adb { host, port, timeout: Duration::from_secs(10), binary: None }
    }

    pub fn at(host: impl Into<String>, port: u16) -> Adb {
        Adb { host: host.into(), port, timeout: Duration::from_secs(10), binary: None }
    }

    /// The adb binary that starts a server ([`ensure_server`](Self::ensure_server)); by default
    /// the SDK's, then the one on `PATH` ([`find_adb_binary`]).
    pub fn with_binary(mut self, binary: impl Into<std::path::PathBuf>) -> Adb {
        self.binary = Some(binary.into());
        self
    }

    /// The adb binary this client would start a server with.
    pub fn binary(&self) -> Option<std::path::PathBuf> {
        self.binary.clone().or_else(find_adb_binary)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Adb {
        self.timeout = timeout;
        self
    }

    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    async fn connect(&self) -> Result<TcpStream> {
        let addr = self.address();
        match tokio::time::timeout(self.timeout, TcpStream::connect(&addr)).await {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                Ok(s)
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => Err(AdbError::NoServer(addr)),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(AdbError::Timeout(format!("connecting to {addr}"))),
        }
    }

    /// Starts the server with `adb start-server` when nothing listens (never restarts a running
    /// one, which would disconnect every other adb user).
    pub async fn ensure_server(&self) -> Result<()> {
        match self.connect().await {
            Ok(_) => Ok(()),
            Err(AdbError::NoServer(addr)) => {
                let adb = self.binary().ok_or_else(|| AdbError::NoServer(addr.clone()))?;
                tracing::info!(adb = %adb.display(), "starting the adb server");
                let status = tokio::process::Command::new(&adb)
                    .args(["-P", &self.port.to_string(), "start-server"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await?;
                if !status.success() {
                    return Err(AdbError::NoServer(addr));
                }
                // a freshly started server may hold connections for about 3 s
                for _ in 0..40 {
                    if self.connect().await.is_ok() {
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(AdbError::NoServer(addr))
            }
            Err(e) => Err(e),
        }
    }

    /// Connects, sends one request, and reads its status; the stream is left for the reply.
    async fn request(&self, payload: &str) -> Result<TcpStream> {
        let mut s = self.connect().await?;
        self.timed(payload, async {
            send(&mut s, payload).await?;
            read_status(&mut s).await
        })
        .await?;
        Ok(s)
    }

    async fn timed<T>(&self, what: &str, f: impl Future<Output = Result<T>>) -> Result<T> {
        match tokio::time::timeout(self.timeout, f).await {
            Ok(r) => r,
            Err(_) => Err(AdbError::Timeout(what.to_string())),
        }
    }

    pub async fn server_version(&self) -> Result<u32> {
        let mut s = self.request("host:version").await?;
        let v = self.timed("host:version", read_hex4_payload(&mut s)).await?;
        u32::from_str_radix(std::str::from_utf8(&v).unwrap_or(""), 16)
            .map_err(|_| AdbError::Protocol(format!("bad version reply {v:?}")))
    }

    pub async fn host_features(&self) -> Result<Vec<String>> {
        let mut s = self.request("host:host-features").await?;
        let v = self.timed("host:host-features", read_hex4_payload(&mut s)).await?;
        Ok(csv(&v))
    }

    /// The current device list (`host:devices-l`).
    pub async fn devices(&self) -> Result<Vec<Device>> {
        let mut s = self.request("host:devices-l").await?;
        let v = self.timed("host:devices-l", read_hex4_payload(&mut s)).await?;
        Ok(devices::parse_long(&String::from_utf8_lossy(&v)))
    }

    /// The device list, kept current by `host:track-devices` in a background task that
    /// reconnects if the adb server restarts. The task stops when every receiver is dropped.
    pub fn watch_devices(&self) -> watch::Receiver<DeviceList> {
        let (tx, rx) = watch::channel(None);
        let adb = self.clone();
        tokio::spawn(async move {
            let mut backoff = Duration::from_millis(250);
            loop {
                match adb.track_devices().await {
                    Ok(mut tracker) => {
                        backoff = Duration::from_millis(250);
                        loop {
                            tokio::select! {
                                r = tracker.next() => match r {
                                    Ok(list) => {
                                        if tx.send(Some(Ok(list))).is_err() {
                                            return;
                                        }
                                    }
                                    Err(e) => {
                                        let _ = tx.send(Some(Err(e.to_string())));
                                        break;
                                    }
                                },
                                _ = tx.closed() => return,
                            }
                        }
                    }
                    Err(e) => {
                        if tx.send(Some(Err(e.to_string()))).is_err() {
                            return;
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = tx.closed() => return,
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        });
        rx
    }

    /// A tracker that yields the full device list on every change (binary proto when the
    /// server supports it, the long text format otherwise).
    pub async fn track_devices(&self) -> Result<DeviceTracker> {
        let proto =
            self.host_features().await.map(|f| f.iter().any(|x| x == "devicetracker_proto_format")).unwrap_or(false);
        let service = if proto { "host:track-devices-proto-binary" } else { "host:track-devices-l" };
        let stream = self.request(service).await?;
        Ok(DeviceTracker { stream, proto, last: None })
    }

    /// The device's feature list (only works while it is online).
    pub async fn device_features(&self, id: TransportId) -> Result<Vec<String>> {
        let req = format!("host-transport-id:{id}:features");
        let mut s = self.request(&req).await?;
        let v = self.timed(&req, read_hex4_payload(&mut s)).await?;
        Ok(csv(&v))
    }

    /// Switches to the device and opens one device service; the stream is then that service.
    pub async fn open_service(&self, id: TransportId, service: &str) -> Result<TcpStream> {
        let mut s = self.connect().await?;
        self.timed(service, async {
            send(&mut s, &format!("host:transport-id:{id}")).await?;
            read_status(&mut s).await?;
            send(&mut s, service).await?;
            read_status(&mut s).await
        })
        .await?;
        Ok(s)
    }

    /// Runs `command` under `sh -c` with the shell protocol, for its output and exit code
    /// ([`AdbError::Cut`] when the stream ends without one).
    ///
    /// The command's stdin stays open with nothing in it, so a command must not read it. Until
    /// 0.5.2 it was closed at once, and Android 8's adbd, which passes that on to a command that
    /// has ended by then, dropped the exit code and often the output of 1 command in 200 (API 26,
    /// 2026-12-26; none of 14,000 since). One such command was enough to end an attach.
    pub async fn shell(&self, id: TransportId, command: &str) -> Result<ShellOutput> {
        let mut s = self.open_service(id, &format!("shell,v2,raw:{command}")).await?;
        self.timed(command, read_shell_packets(&mut s)).await
    }

    /// Runs `command` for as long as its output is read ([`ShellLines`]). When the reader drops,
    /// adbd ends the command, one that `exec`s its last program too.
    pub async fn shell_lines(&self, id: TransportId, command: &str) -> Result<ShellLines> {
        let stream = self.open_service(id, &format!("shell,v2,raw:{command}")).await?;
        Ok(ShellLines { stream, line: Vec::new(), rest: Vec::new() })
    }

    /// `adb forward tcp:0 <remote>`: returns the local port the server bound on 127.0.0.1.
    pub async fn forward(&self, id: TransportId, remote: &str) -> Result<u16> {
        let req = format!("host-transport-id:{id}:forward:tcp:0;{remote}");
        let mut s = self.request(&req).await?;
        self.timed(&req, async {
            read_status(&mut s).await?;
            let port = read_hex4_payload(&mut s).await?;
            std::str::from_utf8(&port)
                .ok()
                .and_then(|p| p.parse().ok())
                .ok_or_else(|| AdbError::Protocol(format!("bad forward port {port:?}")))
        })
        .await
    }

    /// Removes a forward we created (by its local port). Gone already is fine.
    pub async fn kill_forward(&self, id: TransportId, port: u16) -> Result<()> {
        let req = format!("host-transport-id:{id}:killforward:tcp:{port}");
        match self.request(&req).await {
            Ok(mut s) => {
                let _ = self.timed(&req, read_status(&mut s)).await;
                Ok(())
            }
            Err(AdbError::Fail(m)) if m.contains("not found") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// All forwards the server holds, as `(serial, local, remote)`, e.g.
    /// `("emulator-5554", "tcp:51234", "localabstract:traffic-police_com.example_4312")`.
    pub async fn list_forwards(&self) -> Result<Vec<(String, String, String)>> {
        let mut s = self.request("host:list-forward").await?;
        let v = self.timed("host:list-forward", read_hex4_payload(&mut s)).await?;
        Ok(String::from_utf8_lossy(&v)
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                Some((f.next()?.to_string(), f.next()?.to_string(), f.next()?.to_string()))
            })
            .collect())
    }

    /// Listening capture-runtime sockets on the device, from `/proc/net/unix`.
    /// [`AdbError::Unreadable`] when the shell may not read that file (some devices hide it):
    /// then a runtime is found by its name instead ([`socket_name`] of the package and the pid,
    /// checked with [`probe_abstract`](Self::probe_abstract)). Up to 0.3.1 an unreadable file
    /// read as "no sockets".
    pub async fn runtime_sockets(&self, id: TransportId) -> Result<Vec<RuntimeSocket>> {
        let out = self.shell(id, "cat /proc/net/unix").await?;
        let text = out.stdout_text();
        if out.exit != 0 || text.trim().is_empty() {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let said = if said.is_empty() { format!("cat exited with {}", out.exit) } else { said };
            return Err(AdbError::Unreadable(format!("/proc/net/unix cannot be read ({said})")));
        }
        Ok(sockets::parse_proc_net_unix(&text))
    }

    /// Whether something listens on the device's abstract socket `name`. A forward to a missing
    /// socket connects and is closed at once; the capture runtime speaks first (`hello`); a
    /// socket whose process Android froze takes the connection and says nothing until the
    /// process runs again, which counts as there. Nothing is sent: a runtime lets a connection
    /// take over only after `hello_ack`, and takes this one's end as the host going away.
    pub async fn probe_abstract(&self, id: TransportId, name: &str) -> Result<bool> {
        let port = self.forward(id, &format!("localabstract:{name}")).await?;
        let there = async {
            let mut tcp = TcpStream::connect(("127.0.0.1", port)).await?;
            let mut first = [0u8; 1];
            match tokio::time::timeout(PROBE_WAIT, tcp.read(&mut first)).await {
                Ok(Ok(n)) => Ok(n > 0),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => Ok(false),
                Ok(Err(e)) => Err(AdbError::Io(e)),
                Err(_) => Ok(true),
            }
        }
        .await;
        let _ = self.kill_forward(id, port).await;
        there
    }

    /// Debuggable (and profileable) processes once, with names: from `track-app` when the
    /// device has it, else `track-jdwp` plus `/proc/<pid>/cmdline`.
    pub async fn app_processes(&self, id: TransportId, features: &[String]) -> Result<Vec<AppProcess>> {
        let mut procs = if features.iter().any(|f| f == "track_app") {
            let mut s = self.open_service(id, "track-app").await?;
            let msg = self.timed("track-app", read_hex4_payload(&mut s)).await?;
            apps::parse_app_processes(&msg).ok_or_else(|| AdbError::Protocol("bad track-app message".into()))?
        } else {
            let mut s = self.open_service(id, "track-jdwp").await?;
            let msg = self.timed("track-jdwp", read_hex4_payload(&mut s)).await?;
            apps::parse_jdwp(&String::from_utf8_lossy(&msg))
                .into_iter()
                .map(|pid| AppProcess {
                    pid,
                    debuggable: true,
                    profileable: false,
                    architecture: None,
                    process_name: None,
                    package_names: Vec::new(),
                    uid: None,
                })
                .collect()
        };
        let unnamed: Vec<u32> = procs.iter().filter(|p| p.process_name.is_none()).map(|p| p.pid).collect();
        if !unnamed.is_empty() {
            let names = self.process_names(id, &unnamed).await.unwrap_or_default();
            for p in &mut procs {
                if p.process_name.is_none() {
                    p.process_name = names.iter().find(|(pid, _)| *pid == p.pid).map(|(_, n)| n.clone());
                }
            }
        }
        Ok(procs)
    }

    /// `(pid, argv[0])` for the given pids, in one shell command.
    pub async fn process_names(&self, id: TransportId, pids: &[u32]) -> Result<Vec<(u32, String)>> {
        if pids.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<String> = pids.iter().map(u32::to_string).collect();
        // argv[0] is the process name for app processes; NULs separate arguments
        let cmd = format!(
            "for p in {}; do printf '%s ' $p; tr '\\0' '\\n' < /proc/$p/cmdline 2>/dev/null | head -n 1; echo; done",
            list.join(" ")
        );
        let out = self.shell(id, &cmd).await?;
        Ok(out
            .stdout_text()
            .lines()
            .filter_map(|l| {
                let (pid, name) = l.trim().split_once(' ')?;
                Some((pid.parse().ok()?, name.trim().to_string()))
            })
            .filter(|(_, n)| !n.is_empty())
            .collect())
    }

    /// The device's log as a stream of binary records (`exec:` has no terminal in between, so
    /// nothing changes the bytes): `command` is from [`logcat::command`]; read it with
    /// [`logcat::Parser`].
    pub async fn logcat(&self, id: TransportId, command: &str) -> Result<TcpStream> {
        self.open_service(id, &format!("exec:{command}")).await
    }

    /// The uid an installed app's processes run as (Android 8 and newer), which marks all of its
    /// lines in the log; `None` when the package is not installed. `cmd package` asks the running
    /// package manager, where Android 8's `pm` starts a runtime of its own first.
    pub async fn package_uid(&self, id: TransportId, package: &str) -> Result<Option<u32>> {
        let out = self.shell(id, &format!("cmd package list packages -U {}", quote(package))).await?;
        Ok(parse_package_uid(&out.stdout_text(), package))
    }

    /// Pushes a file to the device using the sync protocol. `mode` is the Unix permission
    /// (e.g. `0o644` for read-only, `0o755` for executable); the regular-file flag is added.
    pub async fn push(&self, id: TransportId, data: &[u8], remote_path: &str, mode: u32) -> Result<()> {
        let mut s = self.open_service(id, "sync:").await?;
        let mtime =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0u32, |d| d.as_secs() as u32);
        self.timed(
            &format!("push to {remote_path}"),
            sync::push_file(&mut s, data, remote_path, 0o100000 | mode, mtime),
        )
        .await
    }

    /// Which of the given pids Android's cached-apps freezer has frozen (Android 11+, cgroup
    /// v2: `frozen 1` in the process cgroup's `cgroup.events`). A frozen process runs no code, so
    /// its capture runtime cannot answer until Android thaws it.
    pub async fn frozen_pids(&self, id: TransportId, pids: &[u32]) -> Result<Vec<u32>> {
        if pids.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<String> = pids.iter().map(u32::to_string).collect();
        let cmd = format!(
            "for p in {}; do c=$(sed -n 's/^0:://p' /proc/$p/cgroup 2>/dev/null); \
             [ -n \"$c\" ] && grep -qs '^frozen 1' /sys/fs/cgroup$c/cgroup.events && echo $p; done; true",
            list.join(" ")
        );
        let out = self.shell(id, &cmd).await?;
        Ok(out.stdout_text().lines().filter_map(|l| l.trim().parse().ok()).collect())
    }

    /// Which of the packages are Flutter apps: the engine's library is in the index at the end of
    /// one of their APKs (a split one for the device's kind of processor, mostly). About 30 ms
    /// each.
    pub async fn flutter_packages(&self, id: TransportId, packages: &[&str]) -> Result<Vec<String>> {
        if packages.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<String> = packages.iter().map(|p| quote(p)).collect();
        // (Android 12's grep stops at a line's first NUL, so there are none)
        let cmd = format!(
            "for p in {}; do for a in $(pm path \"$p\"); do tail -c 2097152 \"${{a#package:}}\" | \
             tr '\\0' '\\n' | grep -q -F /libflutter.so && echo \"$p\" && break; done; done; true",
            list.join(" ")
        );
        let out = self.shell(id, &cmd).await?;
        Ok(out.stdout_text().lines().map(|l| l.trim().to_string()).collect())
    }
}

/// The adb binary to start a server with: the SDK's platform-tools, then `PATH`.
pub fn find_adb_binary() -> Option<std::path::PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut candidates = Vec::new();
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(d) = std::env::var_os(var) {
            candidates.push(std::path::PathBuf::from(d).join("platform-tools").join(exe));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(std::path::PathBuf::from(&home).join("Library/Android/sdk/platform-tools").join(exe));
        candidates.push(std::path::PathBuf::from(&home).join("Android/Sdk/platform-tools").join(exe));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(std::path::PathBuf::from(local).join("Android/Sdk/platform-tools").join(exe));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join(exe)));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// The uid on the line of exactly `package` in `cmd package list packages -U` output (it lists every
/// package whose name contains the text, e.g. an overlay `<package>.auto_generated_rro_…`).
fn parse_package_uid(text: &str, package: &str) -> Option<u32> {
    text.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("package:")?;
        let (name, uid) = rest.split_once(" uid:")?;
        // a user's other uids follow after commas
        (name == package).then(|| uid.split(',').next()?.trim().parse().ok())?
    })
}

/// Streams the device list: the full list on every change, identical repeats skipped.
pub struct DeviceTracker {
    stream: TcpStream,
    proto: bool,
    last: Option<Vec<u8>>,
}

impl DeviceTracker {
    /// The next distinct device list. An error means the server went away.
    pub async fn next(&mut self) -> Result<Vec<Device>> {
        loop {
            let msg = read_hex4_payload(&mut self.stream).await?;
            if self.last.as_deref() == Some(&msg[..]) {
                continue;
            }
            let devices = if self.proto {
                devices::parse_proto(&msg).ok_or_else(|| AdbError::Protocol("bad device list".into()))?
            } else {
                devices::parse_long(&String::from_utf8_lossy(&msg))
            };
            self.last = Some(msg);
            return Ok(devices);
        }
    }
}

/// Single-quotes an argument for `sh -c` (`'` becomes `'\''`), as adb's own escape_arg does.
pub fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn csv(v: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(v).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

async fn send(s: &mut TcpStream, payload: &str) -> Result<()> {
    if payload.len() > 0xffff {
        return Err(AdbError::Protocol("request longer than 65535 bytes".into()));
    }
    let mut buf = format!("{:04x}", payload.len()).into_bytes();
    buf.extend_from_slice(payload.as_bytes());
    s.write_all(&buf).await?;
    Ok(())
}

/// `OKAY`, or `FAIL` + hex4 message.
async fn read_status(s: &mut TcpStream) -> Result<()> {
    let mut status = [0u8; 4];
    read_exact(s, &mut status).await?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let msg = read_hex4_payload(s).await?;
            Err(AdbError::Fail(String::from_utf8_lossy(&msg).trim().to_string()))
        }
        other => Err(AdbError::Protocol(format!("unexpected status {:?}", String::from_utf8_lossy(other)))),
    }
}

async fn read_hex4_payload(s: &mut TcpStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    read_exact(s, &mut len).await?;
    let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap_or("x"), 16)
        .map_err(|_| AdbError::Protocol(format!("bad length {:?}", String::from_utf8_lossy(&len))))?;
    let mut buf = vec![0u8; n];
    read_exact(s, &mut buf).await?;
    Ok(buf)
}

pub(crate) async fn read_exact(s: &mut TcpStream, buf: &mut [u8]) -> Result<()> {
    match s.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(AdbError::Protocol("the adb server closed the connection".into()))
        }
        Err(e) => Err(e.into()),
    }
}

/// No packet of the shell protocol is longer (adb's own limit is 1 MiB).
const MAX_PACKET: usize = 16 << 20;

/// Shell protocol v2: `[u8 id][u32 LE length][payload]`; 1 stdout, 2 stderr, 3 exit. The next
/// packet's payload goes into `payload`; its id is returned.
async fn read_shell_packet(s: &mut TcpStream, payload: &mut Vec<u8>) -> Result<u8> {
    let mut head = [0u8; 5];
    read_or_cut(s, &mut head).await?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_PACKET {
        return Err(AdbError::Protocol(format!("a shell packet of {len} bytes")));
    }
    payload.resize(len, 0);
    read_or_cut(s, payload).await?;
    Ok(head[0])
}

async fn read_shell_packets(s: &mut TcpStream) -> Result<ShellOutput> {
    let mut out = ShellOutput { stdout: Vec::new(), stderr: Vec::new(), exit: 0 };
    let mut payload = Vec::new();
    loop {
        match read_shell_packet(s, &mut payload).await? {
            1 => out.stdout.extend_from_slice(&payload),
            2 => out.stderr.extend_from_slice(&payload),
            3 => {
                out.exit = payload.first().copied().ok_or(AdbError::Cut)?;
                return Ok(out);
            }
            _ => {}
        }
    }
}

/// What a command that runs on prints, line by line ([`Adb::shell_lines`]).
pub struct ShellLines {
    stream: TcpStream,
    /// A line that has not ended yet.
    line: Vec<u8>,
    /// Output after the last line returned.
    rest: Vec<u8>,
}

impl ShellLines {
    /// The next line of its output, without its end; `None` once the command ended (what it wrote
    /// after its last line's end is left out). Not cancel-safe: what a packet had may be lost.
    pub async fn next(&mut self) -> Result<Option<String>> {
        let mut payload = Vec::new();
        loop {
            if let Some(i) = self.rest.iter().position(|b| *b == b'\n') {
                self.line.extend(self.rest.drain(..=i));
                let line = String::from_utf8_lossy(&self.line).trim_end().to_string();
                self.line.clear();
                return Ok(Some(line));
            }
            self.line.append(&mut self.rest);
            match read_shell_packet(&mut self.stream, &mut payload).await? {
                1 => std::mem::swap(&mut self.rest, &mut payload),
                3 => return Ok(None),
                _ => {}
            }
        }
    }
}

async fn read_or_cut(s: &mut TcpStream, buf: &mut [u8]) -> Result<()> {
    match s.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(AdbError::Cut),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_uid_of_exactly_the_package() {
        let out = "package:com.android.settings uid:1000\npackage:com.android.settings.auto_generated_rro_product__ uid:10029\n";
        assert_eq!(super::parse_package_uid(out, "com.android.settings"), Some(1000));
        assert_eq!(super::parse_package_uid(out, "com.android.settings.auto_generated_rro_product__"), Some(10029));
        assert_eq!(
            super::parse_package_uid("package:com.example.app uid:10123,1010123\n", "com.example.app"),
            Some(10123)
        );
        assert_eq!(super::parse_package_uid("", "com.example.app"), None);
    }

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    /// A scripted adb server: for each connection, expects requests, sends canned replies and ends
    /// the stream. A test awaits the handle last, for what the server found wrong.
    async fn fake_server(script: Vec<Vec<(&'static str, Vec<u8>)>>) -> (Adb, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for conn in script {
                let (mut s, _) = listener.accept().await.unwrap();
                for (expect, reply) in conn {
                    let mut len = [0u8; 4];
                    s.read_exact(&mut len).await.unwrap();
                    let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap();
                    let mut req = vec![0u8; n];
                    s.read_exact(&mut req).await.unwrap();
                    assert_eq!(String::from_utf8(req).unwrap(), expect);
                    s.write_all(&reply).await.unwrap();
                }
                let _ = s.shutdown().await;
                // Read until the client hangs up: closing with unread bytes resets the
                // connection on Windows, and the client would lose the reply. It has nothing more
                // to say: a shell command's stdin is left alone (see `Adb::shell`).
                let mut rest = Vec::new();
                let _ = s.read_to_end(&mut rest).await;
                assert!(rest.is_empty(), "sent after the last request: {rest:?}");
            }
        });
        (Adb::at("127.0.0.1", port).with_timeout(Duration::from_secs(2)), server)
    }

    #[tokio::test]
    async fn version_features_and_forward() {
        let (adb, server) = fake_server(vec![
            vec![("host:version", b"OKAY00040029".to_vec())],
            vec![("host:host-features", b"OKAY001fshell_v2,track_app,app_info,cmd".to_vec())],
            vec![(
                "host-transport-id:14:forward:tcp:0;localabstract:traffic-police_app_77",
                b"OKAYOKAY000553603".to_vec(),
            )],
            vec![("host-transport-id:14:forward:tcp:0;localabstract:x", b"FAIL0000".to_vec())],
        ])
        .await;
        assert_eq!(adb.server_version().await.unwrap(), 41);
        assert_eq!(adb.host_features().await.unwrap(), vec!["shell_v2", "track_app", "app_info", "cmd"]);
        assert_eq!(adb.forward(14, "localabstract:traffic-police_app_77").await.unwrap(), 53603);
        let e = adb.forward(14, "localabstract:x").await.unwrap_err();
        assert!(e.to_string().contains("device not found"), "{e}");
        server.await.unwrap();
    }

    /// One connection of [`fake_server`]: the device runs `echo hello`, and this is its stream.
    fn echo_hello(stream: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
        vec![("host:transport-id:9", b"OKAY".to_vec()), ("shell,v2,raw:echo hello", [b"OKAY", stream].concat())]
    }

    #[tokio::test]
    async fn shell_v2_collects_output_and_exit_code() {
        let stream = b"\x01\x06\0\0\0hello\n\x02\x03\0\0\0err\x03\x01\0\0\0\x07";
        let (adb, server) = fake_server(vec![echo_hello(stream)]).await;
        let out = adb.shell(9, "echo hello").await.unwrap();
        assert_eq!(out.stdout, b"hello\n");
        assert_eq!(out.stderr, b"err");
        assert_eq!(out.exit, 7);
        server.await.unwrap();
    }

    /// What the command printed so far may be a part of it, so it is an error, not a result with
    /// some exit code: that read as "run-as refused" and as "the app has no sockets".
    #[tokio::test]
    async fn a_command_without_its_exit_code_is_cut() {
        // before any output, after it, and in the middle of a packet
        let streams: [&[u8]; 4] = [b"", b"\x01\x06\0\0\0hello\n", b"\x01\x06\0\0\0hel", b"\x01\x06\0"];
        let (adb, server) = fake_server(streams.iter().map(|s| echo_hello(s)).collect()).await;
        for stream in streams {
            let e = adb.shell(9, "echo hello").await.unwrap_err();
            assert!(matches!(e, AdbError::Cut), "{stream:?}: {e}");
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_running_commands_lines_come_one_by_one() {
        // two lines in one packet, one cut between two, stderr between them, and the exit
        let stream = b"\x01\x09\0\0\0one\r\ntwo\n\x01\x03\0\0\0thr\x02\x03\0\0\0err\x01\x04\0\0\0ee\n!\x03\x01\0\0\0\0";
        let (adb, server) = fake_server(vec![echo_hello(stream), echo_hello(b"\x01\x04\0\0\0one\n")]).await;
        let mut lines = adb.shell_lines(9, "echo hello").await.unwrap();
        for want in ["one", "two", "three"] {
            assert_eq!(lines.next().await.unwrap().as_deref(), Some(want));
        }
        assert_eq!(lines.next().await.unwrap(), None);
        drop(lines);
        // the device went away
        let mut lines = adb.shell_lines(9, "echo hello").await.unwrap();
        assert_eq!(lines.next().await.unwrap().as_deref(), Some("one"));
        assert!(matches!(lines.next().await, Err(AdbError::Cut)));
        drop(lines);
        server.await.unwrap();
    }

    /// A length no adbd sends is a broken stream, not a buffer of that size.
    #[tokio::test]
    async fn a_shell_packet_of_4_gigabytes_is_refused() {
        let (adb, server) = fake_server(vec![echo_hello(b"\x01\xff\xff\xff\xffhello")]).await;
        let e = adb.shell(9, "echo hello").await.unwrap_err();
        assert!(matches!(&e, AdbError::Protocol(m) if m.contains("4294967295 bytes")), "{e}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn no_server_is_reported_clearly() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let e = Adb::at("127.0.0.1", port).server_version().await.unwrap_err();
        assert!(matches!(e, AdbError::NoServer(_)), "{e}");
    }

    #[test]
    fn quoting_for_sh() {
        assert_eq!(quote("it's"), "'it'\\''s'");
    }
}
