//! `traffic-police doctor` (ARCHITECTURE.md §5.12): checks what capture needs, in order, and
//! prints a fix for each failure. It only reads: nothing on the host or the device changes (the
//! adb server is not even started).

use std::fmt::Write as _;
use std::sync::Arc;

use traffic_police_adb::{Adb, AdbError, AppProcess, Device, RuntimeSocket, quote};
use traffic_police_backends::attach::{self, ABIS};
use traffic_police_backends::device::THAW;
use traffic_police_backends::webview::{self, Pages};
use traffic_police_backends::{AgentKit, Beside, DeviceTarget, flutter};
use traffic_police_tui::share::describe;
use traffic_police_tui::theme::Depth;

use crate::config;

/// A page of the guide, for a fix that takes more than a line. (Its address: most people have no copy
/// of the repository. Until 0.5.3 all of it was in the README.)
macro_rules! guide {
    ($page:literal) => {
        concat!("https://github.com/git-krishnabisht/traffic-police/blob/master/docs/guide/", $page)
    };
}

/// What doctor looks at: the same flags as capture.
pub struct Target {
    /// `--project`: where `.traffic-police/` is (else found from the working directory).
    pub project: Option<std::path::PathBuf>,
    pub serial: Option<String>,
    pub package: Option<String>,
    pub process: Option<String>,
    pub pid: Option<u32>,
    pub attach: bool,
    pub flutter: bool,
    /// In attach mode: the agent it would use, or why there is none.
    pub agent: Option<anyhow::Result<Arc<AgentKit>>>,
    /// Where the sessions of apps are kept.
    pub sessions: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Ok,
    Warn,
    Fail,
    Note,
}

/// The report as it is printed.
#[derive(Default)]
pub struct Report {
    pub text: String,
    pub failures: usize,
    pub warnings: usize,
}

impl Report {
    fn section(&mut self, title: &str) {
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        let _ = writeln!(self.text, "{title}");
    }

    fn check(&mut self, mark: Mark, what: impl AsRef<str>, fix: Option<&str>) {
        let sign = match mark {
            Mark::Ok => "✓",
            Mark::Warn => "!",
            Mark::Fail => "✗",
            Mark::Note => "·",
        };
        match mark {
            Mark::Warn => self.warnings += 1,
            Mark::Fail => self.failures += 1,
            _ => {}
        }
        let _ = writeln!(self.text, "  {sign} {}", what.as_ref());
        if let Some(fix) = fix {
            let _ = writeln!(self.text, "      fix: {fix}");
        }
    }

    fn summary(&mut self) {
        let line = match (self.failures, self.warnings) {
            (0, 0) => "All checks passed.".to_string(),
            (0, w) => format!("No problems; {w} warning{}.", plural(w)),
            (f, 0) => format!("{f} problem{} found.", plural(f)),
            (f, w) => format!("{f} problem{} and {w} warning{} found.", plural(f), plural(w)),
        };
        let _ = writeln!(self.text, "\n{line}");
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// `Android Debug Bridge version 1.0.41` → 41.
fn client_version(out: &str) -> Option<u32> {
    let line = out.lines().find(|l| l.contains("Android Debug Bridge version"))?;
    line.rsplit('.').next()?.trim().parse().ok()
}

/// The config file: read, missing (defaults apply), or with problems, each on a line of its own.
fn config_check(r: &mut Report, settings: &config::Loaded) {
    match (&settings.path, settings.problems.is_empty()) {
        (Some(p), true) => r.check(Mark::Ok, format!("config {}", p.display()), None),
        (None, true) => {
            let where_ = config::path().map_or("(no config location)".into(), |p| p.display().to_string());
            r.check(Mark::Note, format!("no config file ({where_}); defaults apply"), None);
        }
        (path, false) => {
            let name = path.as_ref().map_or("config".into(), |p| p.display().to_string());
            r.check(
                Mark::Fail,
                format!(
                    "{name}: {} problem{}; defaults apply to them",
                    settings.problems.len(),
                    plural(settings.problems.len())
                ),
                Some(concat!("fix the lines below; every setting, and what it takes: ", guide!("config.md"))),
            );
            for p in &settings.problems {
                let _ = writeln!(r.text, "      {p}");
            }
        }
    }
}

/// The sessions that are kept to go on where the user left off, in `dir`: how many there are, and
/// how to have none.
fn sessions_check(r: &mut Report, days: u32, dir: Option<std::path::PathBuf>) {
    let Some(dir) = dir else { return };
    if days == 0 {
        return r.check(Mark::Note, "sessions are not kept when you quit ([storage] keep_sessions = 0)", None);
    }
    let (n, bytes) = traffic_police_core::kept::Shelf::new(dir.clone()).size();
    let size = traffic_police_core::fmt::bytes(bytes);
    let what = format!(
        "{n} session{} kept in {} ({size}), {days} day{} after the last use each",
        plural(n),
        dir.display(),
        plural(days as usize)
    );
    r.check(Mark::Note, what, None);
}

/// Runs the checks and returns the report.
pub async fn run(t: &Target, settings: &config::Loaded, adb: &Adb) -> Report {
    let mut r = Report::default();
    r.section("Host");
    let server = adb.server_version().await;
    match &server {
        Ok(v) => r.check(Mark::Ok, format!("adb server at {} answers (version {v})", adb.address()), None),
        Err(AdbError::NoServer(addr)) => r.check(
            Mark::Fail,
            format!("no adb server at {addr}"),
            Some("run `adb start-server` (traffic-police starts it when it captures), or check [adb] server and ADB_SERVER_SOCKET"),
        ),
        Err(e) => r.check(
            Mark::Fail,
            format!("the adb server at {} does not answer: {e}", adb.address()),
            Some("check [adb] server and ADB_SERVER_SOCKET; if adb itself hangs, restart it with `adb kill-server` then `adb start-server` (this also disconnects Android Studio)"),
        ),
    }
    let binary = adb.binary();
    match binary {
        Some(bin) => {
            let out = std::process::Command::new(&bin).arg("version").output();
            let version = out.as_ref().ok().and_then(|o| client_version(&String::from_utf8_lossy(&o.stdout)));
            match (version, &server) {
                (Some(c), Ok(s)) if c == *s => {
                    r.check(Mark::Ok, format!("adb binary {} is 1.0.{c}, the same as the server", bin.display()), None)
                }
                (Some(c), Ok(s)) => r.check(
                    Mark::Warn,
                    format!("adb binary {} is 1.0.{c}, the server is version {s}", bin.display()),
                    Some("an adb of another version restarts the server when used, which disconnects Android Studio and every other adb user; put the server's adb first on PATH, or set [adb] path"),
                ),
                (Some(c), Err(_)) => r.check(Mark::Ok, format!("adb binary {} is 1.0.{c}", bin.display()), None),
                (None, _) => r.check(Mark::Warn, format!("{} did not report its version", bin.display()), None),
            }
        }
        None => r.check(
            Mark::Warn,
            "no adb binary found (needed only to start the adb server)",
            Some("install the Android SDK platform-tools, or set [adb] path"),
        ),
    }
    config_check(&mut r, settings);
    sessions_check(&mut r, settings.keep_sessions(), t.sessions.clone());
    let start = t.project.clone().map_or_else(std::env::current_dir, Ok);
    match start.as_ref().map(|d| traffic_police_core::project::find(d)) {
        Ok(Ok(Some(p))) if p.warnings.is_empty() => {
            r.check(Mark::Ok, format!("project config in {}", p.root.join(".traffic-police").display()), None)
        }
        Ok(Ok(Some(p))) => {
            for w in &p.warnings {
                r.check(Mark::Warn, format!("project config: {w}"), None);
            }
        }
        Ok(Err(e)) => r.check(
            Mark::Fail,
            format!("project config: {e}"),
            Some(concat!("correct the file at the place named, or remove it: ", guide!("config.md#project-config"))),
        ),
        _ => {}
    }
    let rules_dir = match &t.project {
        Some(p) => Some(p.join(traffic_police_core::project::DIR)),
        None => start.as_ref().ok().and_then(|d| traffic_police_core::rules::find_dir(d)),
    };
    if let Some(path) = rules_dir.map(|d| d.join(traffic_police_core::rules::FILE)).filter(|p| p.is_file()) {
        let f = traffic_police_core::rules::load(&path);
        if f.is_valid() {
            let on = f.set.rules.iter().filter(|x| x.enabled).count();
            r.check(
                Mark::Ok,
                format!("rules {}: {} rule{}, {on} on", path.display(), f.entries.len(), plural(f.entries.len())),
                None,
            );
        } else {
            r.check(
                Mark::Fail,
                format!("rules {}: {} problem{}", path.display(), f.problems.len(), plural(f.problems.len())),
                Some("fix the lines below; until then no rules apply (docs/PROTOCOL.md §8 has the format)"),
            );
            for p in &f.problems {
                let _ = writeln!(r.text, "      {p}");
            }
        }
    }
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    match crossterm::terminal::size().ok().filter(|_| tty).ok_or(()) {
        Ok((w, h)) if w >= traffic_police_tui::ui::MIN_WIDTH && h >= traffic_police_tui::ui::MIN_HEIGHT => {
            r.check(Mark::Ok, format!("terminal {w}×{h} · {}", depth_label(Depth::detect())), None)
        }
        Ok((w, h)) => r.check(
            Mark::Warn,
            format!(
                "terminal {w}×{h} is smaller than the {}×{} the UI needs",
                traffic_police_tui::ui::MIN_WIDTH,
                traffic_police_tui::ui::MIN_HEIGHT
            ),
            Some("make the window larger (headless commands work at any size)"),
        ),
        Err(_) => r.check(Mark::Note, format!("not a terminal · {}", depth_label(Depth::detect())), None),
    }
    let mode = settings.clipboard().unwrap_or_default();
    match describe(mode) {
        Ok(how) => r.check(Mark::Ok, format!("clipboard: {how}"), None),
        Err(e) => {
            r.check(Mark::Warn, format!("clipboard: {e}"), Some("install one, or set [ui] clipboard = \"osc52\""))
        }
    }
    if let Some(agent) = &t.agent {
        match agent {
            Ok(kit) => r.check(Mark::Ok, format!("agent for attach mode: {} ({})", kit.origin, ABIS.join(", ")), None),
            Err(e) => r.check(
                Mark::Fail,
                format!("agent for attach mode: {e:#}"),
                Some("build it (cd android && ./gradlew :attach-agent:agentArtifacts) or give --agent-dir; release binaries have it built in"),
            ),
        }
    }

    r.section("Devices");
    if server.is_err() {
        r.check(Mark::Note, "not checked without an adb server", None);
        r.summary();
        return r;
    }
    let devices = match adb.devices().await {
        Ok(d) => d,
        Err(e) => {
            r.check(
                Mark::Fail,
                format!("the device list failed: {e}"),
                Some("run `adb devices`; if it hangs too, restart adb with `adb kill-server` then `adb start-server` (this also disconnects Android Studio)"),
            );
            r.summary();
            return r;
        }
    };
    if devices.is_empty() {
        r.check(Mark::Fail, "no devices", Some("connect a device with USB debugging on, or start an emulator"));
    }
    let wanted: Vec<&Device> = devices.iter().filter(|d| t.serial.as_ref().is_none_or(|s| &d.serial == s)).collect();
    if let Some(s) = &t.serial
        && wanted.is_empty()
    {
        r.check(Mark::Fail, format!("no device {s}"), Some("check the serial with `adb devices`"));
    }
    let mut checked: Vec<(&Device, u32)> = Vec::new();
    for d in &wanted {
        match d.state.as_str() {
            "device" => {
                let props = adb
                    .shell(d.transport_id, "getprop ro.build.version.sdk; getprop ro.build.version.release")
                    .await
                    .map(|o| o.stdout_text())
                    .unwrap_or_default();
                let mut lines = props.lines();
                let api: Option<u32> = lines.next().and_then(|l| l.trim().parse().ok());
                let release = lines.next().unwrap_or("").trim().to_string();
                match api {
                    Some(a) if a >= 26 => {
                        r.check(Mark::Ok, format!("{} online · Android {release} (API {a})", d.label()), None);
                        checked.push((d, a));
                    }
                    Some(a) => r.check(
                        Mark::Fail,
                        format!("{} is Android {release} (API {a})", d.label()),
                        Some("traffic-police needs Android 8.0 (API 26) or newer"),
                    ),
                    None => r.check(Mark::Warn, format!("{} online; its API level did not read", d.label()), None),
                }
            }
            "unauthorized" => r.check(
                Mark::Fail,
                format!("{} is unauthorized", d.label()),
                Some("unlock the device and accept \"Allow USB debugging\""),
            ),
            "offline" => r.check(
                Mark::Fail,
                format!("{} is offline", d.label()),
                Some("reconnect the cable; for an emulator, restart it"),
            ),
            other => r.check(Mark::Fail, format!("{} is {other}", d.label()), Some("it must be in the `device` state")),
        }
    }

    let Some(package) = &t.package else {
        r.check(Mark::Note, "give --package to check an app", None);
        r.summary();
        return r;
    };
    let (device, api) = match checked.as_slice() {
        [one] => *one,
        [] => {
            r.summary();
            return r;
        }
        _ => {
            r.section(&format!("App {package}"));
            r.check(Mark::Fail, "several devices are online", Some("give --serial to choose one"));
            r.summary();
            return r;
        }
    };
    let id = device.transport_id;
    r.section(&format!("App {package} on {}", device.label()));
    let q = quote(package);
    let path = match adb.shell(id, &format!("pm path {q}")).await {
        Ok(o) => o.stdout_text(),
        Err(e) => {
            r.check(
                Mark::Fail,
                format!("the device did not say whether it is installed: {e}"),
                Some("check that the device is still connected (adb devices), then run doctor again"),
            );
            r.summary();
            return r;
        }
    };
    if !path.contains("package:") {
        let fix = if t.attach {
            "install a debug build of the app"
        } else if t.flutter {
            "install a debug or profile build of the app"
        } else {
            "install a debug build of the app with the traffic-police library"
        };
        r.check(Mark::Fail, "not installed", Some(fix));
        r.summary();
        return r;
    }
    r.check(Mark::Ok, "installed", None);
    let run_as = adb.shell(id, &format!("run-as {q} id")).await;
    let disabled =
        adb.shell(id, "getprop ro.boot.disable_runas").await.map(|o| o.stdout_text().trim() == "1").unwrap_or(false);
    match &run_as {
        Ok(o) if o.exit == 0 => r.check(Mark::Ok, "debuggable (run-as works)", None),
        Ok(o) => {
            let why = format!("{}{}", String::from_utf8_lossy(&o.stderr), o.stdout_text()).trim().to_string();
            let flags = adb
                .shell(id, &format!("dumpsys package {q} | grep -m 1 -E 'pkgFlags=|flags=\\['"))
                .await
                .map(|o| o.stdout_text())
                .unwrap_or_default();
            if disabled && flags.contains("DEBUGGABLE") {
                if t.attach {
                    r.check(
                        Mark::Fail,
                        "debuggable, but run-as is disabled on this device (ro.boot.disable_runas)",
                        Some("attach mode copies the agent into the app with run-as: use another device, or library mode"),
                    );
                } else if t.flutter {
                    r.check(
                        Mark::Ok,
                        "debuggable (run-as is disabled on this device; flutter mode does not use it)",
                        None,
                    );
                } else {
                    r.check(
                        Mark::Warn,
                        "debuggable, but run-as is disabled on this device (ro.boot.disable_runas)",
                        Some("library mode works without run-as; attach mode needs another device"),
                    );
                }
            } else {
                r.check(
                    Mark::Fail,
                    format!("not debuggable ({why})"),
                    Some(if t.flutter {
                        "install a debug or profile build; a release build has no Dart VM service"
                    } else {
                        "install a debug build (android:debuggable); capture never runs in release builds"
                    }),
                );
            }
        }
        Err(e) => r.check(Mark::Warn, format!("run-as did not run: {e}"), None),
    }
    let sockets = match adb.runtime_sockets(id).await {
        // flutter mode has no socket of ours
        _ if t.flutter => Vec::new(),
        Ok(s) => {
            r.check(Mark::Ok, "/proc/net/unix is readable", None);
            s
        }
        Err(AdbError::Unreadable(why)) => {
            // the runtime's socket is found by its name instead (package and pid)
            match traffic_police_backends::device::package_sockets(adb, device, package, None).await {
                Ok(found) => {
                    r.check(
                        Mark::Ok,
                        format!("{why}: the capture runtime is looked for by its socket name instead"),
                        None,
                    );
                    found
                }
                Err(e) => {
                    r.check(
                        Mark::Fail,
                        format!("{why}, and its socket names could not be checked: {e}"),
                        Some("check that the device is still connected (adb devices), then run doctor again"),
                    );
                    Vec::new()
                }
            }
        }
        Err(e) => {
            r.check(
                Mark::Fail,
                format!("/proc/net/unix did not read: {e}"),
                Some("check that the device is still connected (adb devices), then run doctor again"),
            );
            Vec::new()
        }
    };
    let mine: Vec<u32> = sockets.iter().filter(|s| s.is_for(package)).map(|s| s.pid).collect();
    let features = adb.device_features(id).await.unwrap_or_default();
    let procs = adb.app_processes(id, &features).await.unwrap_or_default();
    let of_package: Vec<&AppProcess> = procs.iter().filter(|p| attach::of_package(p, package)).collect();
    let name_of = |pid: u32| {
        of_package.iter().find(|p| p.pid == pid).and_then(|p| p.process_name.clone()).unwrap_or_else(|| "?".into())
    };
    if t.attach {
        let run_as_works = run_as.as_ref().is_ok_and(|o| o.exit == 0);
        let running: Vec<&RuntimeSocket> = sockets.iter().filter(|s| s.is_for(package)).collect();
        attach_checks(&mut r, adb, device, api, package, t, &of_package, &running, run_as_works).await;
    } else if t.flutter {
        flutter_checks(&mut r, adb, device, package, t).await;
    } else if mine.is_empty() {
        let fix = if of_package.is_empty() {
            concat!(
                "start the app (or use --launch); its debug build needs the traffic-police library: ",
                guide!("library-mode.md")
            )
        } else {
            concat!(
                "the app runs, but no capture runtime answers: add the traffic-police library to its debug build: ",
                guide!("library-mode.md")
            )
        };
        r.check(Mark::Fail, "no capture runtime is listening", Some(fix));
    } else {
        let list: Vec<String> = mine.iter().map(|&pid| format!("{} (pid {pid})", name_of(pid))).collect();
        r.check(Mark::Ok, format!("capture runtime listening in {}", list.join(", ")), None);
        if let Some(want) = &t.process
            && !mine.iter().any(|&pid| name_of(pid) == *want)
        {
            r.check(
                Mark::Fail,
                format!("no capture runtime in process {want}"),
                Some("check --process, or start that process"),
            );
        }
        if let Some(want) = t.pid
            && !mine.contains(&want)
        {
            r.check(
                Mark::Fail,
                format!("no capture runtime in pid {want}"),
                Some("check --pid (it changes when the app restarts)"),
            );
        }
    }
    let pids: Vec<u32> = of_package.iter().map(|p| p.pid).collect();
    let frozen = adb.frozen_pids(id, &pids).await.unwrap_or_default();
    // what else is read of the process that would be captured
    if let Some(p) = attach::pick_process(&procs, package, t.process.as_deref(), t.pid, None)
        && p.debuggable
        && !frozen.contains(&p.pid)
    {
        side_checks(&mut r, adb, device, package, p.pid, t.flutter, settings.beside()).await;
    }
    if !of_package.is_empty() {
        let list: Vec<String> = of_package
            .iter()
            .map(|p| {
                format!(
                    "{} {}{}",
                    p.process_name.as_deref().unwrap_or("?"),
                    p.pid,
                    if p.debuggable { "" } else { " (not debuggable)" }
                )
            })
            .collect();
        r.check(Mark::Note, format!("app processes: {}", list.join(", ")), None);
        for pid in frozen {
            let what = format!("{} (pid {pid}) is frozen by Android (a cached app)", name_of(pid));
            r.check(Mark::Warn, what, Some(THAW));
        }
    }
    r.summary();
    r
}

/// Flutter mode's checks (ARCHITECTURE.md §5.16): the app's Dart VM service, found and connected
/// to as a session does it.
async fn flutter_checks(r: &mut Report, adb: &Adb, device: &Device, package: &str, t: &Target) {
    let target = DeviceTarget {
        package: package.to_string(),
        process: t.process.clone(),
        pid: t.pid,
        flutter: true,
        ..DeviceTarget::default()
    };
    match flutter::check(adb, device, &target).await {
        Ok(Some(s)) => {
            let tool = if s.through_a_tool { ", through the Flutter tool that runs the app" } else { "" };
            r.check(Mark::Ok, format!("its Dart VM service answers (Dart {}){tool}", s.dart), None);
            match s.trouble {
                None => r.check(Mark::Ok, "its dart:io requests can be read", None),
                Some(why) => r.check(Mark::Fail, why.what, Some(why.fix)),
            }
        }
        Ok(None) => r.check(Mark::Note, "the app is not running: start it (or use --launch)", None),
        Err(why) => r.check(Mark::Fail, why.what, Some(why.fix)),
    }
}

/// The process's other sides (ARCHITECTURE.md §5.18): what is read of it beside its capture.
async fn side_checks(
    r: &mut Report,
    adb: &Adb,
    device: &Device,
    package: &str,
    pid: u32,
    flutter_mode: bool,
    which: Beside,
) {
    // (flutter mode's own checks have the first)
    let is_flutter = async {
        let found = adb.flutter_packages(device.transport_id, &[package]).await;
        found.is_ok_and(|found| !found.is_empty())
    };
    if !flutter_mode && is_flutter.await {
        let what = "its Flutter requests (dart:io)";
        let target = DeviceTarget { package: package.to_string(), pid: Some(pid), ..DeviceTarget::default() };
        if which.dart {
            let found = flutter::check(adb, device, &target).await;
            let trouble = match &found {
                Ok(None) => None,
                Ok(Some(s)) if s.trouble.is_none() => {
                    r.check(Mark::Ok, format!("{what} can be read (Dart {})", s.dart), None);
                    None
                }
                Ok(Some(s)) => s.trouble.as_ref(),
                Err(why) => Some(why),
            };
            match trouble {
                Some(t) if t.is_not_open() => {
                    r.check(Mark::Note, format!("{what} are read once its Flutter part is open"), None)
                }
                Some(t) => r.check(Mark::Warn, format!("{what} cannot be read: {}", t.what), Some(t.fix)),
                None => {}
            }
        } else {
            r.check(Mark::Note, format!("{what} are not read: [capture] dart is off"), None);
        }
    }
    if !which.webview {
        r.check(Mark::Note, "its web pages are not read: [capture] webview is off", None);
        return;
    }
    match webview::check(adb, device, pid).await {
        Ok(Pages::Open(version)) => r.check(Mark::Ok, format!("its web pages can be read (WebView {version})"), None),
        Ok(Pages::Closed(version)) => r.check(
            Mark::Warn,
            format!("its web pages cannot be read (WebView {version})"),
            Some("call WebView.setWebContentsDebuggingEnabled(true) in the app's debug build"),
        ),
        Ok(Pages::TooOld(version)) => r.check(
            Mark::Warn,
            format!("its web pages cannot be read (WebView {version}, which is too old)"),
            Some("update Android System WebView on the device, or use an emulator with the Play Store"),
        ),
        Ok(Pages::None) => {
            r.check(Mark::Note, "it has no web page open: a WebView's requests are read once it has", None)
        }
        Err(why) => r.check(
            Mark::Warn,
            format!("its web pages did not answer: {why}"),
            Some("open the app, and run doctor again"),
        ),
    }
}

/// Attach mode's checks on the device (ARCHITECTURE.md §5.12): the process's ABI, the page size,
/// `code_cache` through `run-as`, how capture from launch works here, startup agents left
/// behind, and the hooks of an agent that runs.
#[allow(clippy::too_many_arguments)]
async fn attach_checks(
    r: &mut Report,
    adb: &Adb,
    device: &Device,
    api: u32,
    package: &str,
    t: &Target,
    of_package: &[&AppProcess],
    running: &[&RuntimeSocket],
    run_as_works: bool,
) {
    let id = device.transport_id;
    let q = quote(package);
    // the Host section reported where the agent comes from
    let kit = t.agent.as_ref().and_then(|a| a.as_ref().ok());
    // the process's ABI (or the one the app will start with) needs its own agent
    let target = attach::pick_process(
        &of_package.iter().map(|p| (*p).clone()).collect::<Vec<_>>(),
        package,
        t.process.as_deref(),
        t.pid,
        None,
    )
    .cloned();
    let isa = target.as_ref().and_then(|p| p.architecture.as_deref());
    match attach::process_abi(adb, device, package, isa).await {
        Ok(abi) => {
            let who = match &target {
                Some(p) => format!("{} (pid {}) runs as {abi}", p.process_name.as_deref().unwrap_or(package), p.pid),
                None => format!("the app starts as {abi}"),
            };
            match kit.map(|k| k.agent_for_abi(&abi).is_some()) {
                Some(true) | None if ABIS.contains(&abi.as_str()) => {
                    r.check(Mark::Ok, format!("{who}: the agent is built for it"), None)
                }
                _ => r.check(
                    Mark::Fail,
                    format!("{who}: the agent is built for {} only", ABIS.join(", ")),
                    Some("use a device or emulator image with one of those ABIs, or library mode"),
                ),
            }
        }
        Err(e) => r.check(Mark::Warn, format!("the app's ABI did not read: {e}"), None),
    }
    let page = adb
        .shell(id, "getconf PAGE_SIZE 2>/dev/null")
        .await
        .ok()
        .and_then(|o| o.stdout_text().trim().parse::<u32>().ok())
        .unwrap_or(4096);
    r.check(Mark::Ok, format!("memory pages of {} KB: the agent is aligned for 4 and 16 KB pages", page / 1024), None);
    if run_as_works {
        let cache = adb.shell(id, &format!("run-as {q} sh -c 'test -d code_cache && test -w code_cache'")).await;
        match cache {
            Ok(o) if o.exit == 0 => r.check(Mark::Ok, "code_cache is writable through run-as", None),
            Ok(_) => r.check(
                Mark::Fail,
                "code_cache is not writable through run-as",
                Some("the agent goes into the app's code_cache: reinstall the app, or clear its data"),
            ),
            Err(e) => r.check(Mark::Warn, format!("code_cache did not check: {e}"), None),
        }
    }
    let launch = match api {
        30.. => {
            "the app's next starts load the agent themselves (a startup agent), so their first requests are captured"
        }
        27..30 => {
            "--launch starts the app with the agent (best effort on Android 8.1 and 9); its later starts are attached to once they run"
        }
        _ => {
            "Android 8.0 cannot load an agent as the app starts: each start is attached to right after, so its first requests may be missed"
        }
    };
    r.check(Mark::Note, launch, None);
    if run_as_works {
        let listing = adb
            .shell(
                id,
                &format!(
                    "run-as {q} sh -c 'ls code_cache/startup_agents 2>/dev/null; echo ---; cat code_cache/traffic-police/agent.conf 2>/dev/null; echo ---; date +%s'"
                ),
            )
            .await
            .map(|o| o.stdout_text())
            .unwrap_or_default();
        let mut parts = listing.split("---\n");
        let agents: Vec<&str> = parts.next().unwrap_or("").lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let conf = parts.next().unwrap_or("");
        let now_ms = parts.next().and_then(|n| n.trim().parse::<i64>().ok()).map(|s| s * 1000);
        let expires =
            conf.lines().find_map(|l| l.strip_prefix("expires_at_ms=")).and_then(|v| v.trim().parse::<i64>().ok());
        let others: Vec<&str> = agents.iter().copied().filter(|a| *a != attach::AGENT_LIB).collect();
        if agents.contains(&attach::AGENT_LIB) {
            match (expires, now_ms) {
                (Some(e), Some(now)) if e > now => r.check(
                    Mark::Note,
                    format!(
                        "a startup agent is in the app for {} more minutes: a traffic-police watches it (or ended moments ago)",
                        (e - now) / 60_000 + 1
                    ),
                    None,
                ),
                _ => r.check(
                    Mark::Warn,
                    "a startup agent is left in the app from a traffic-police that did not finish; it has expired and does nothing",
                    Some(&format!("adb -s {} shell run-as {package} rm code_cache/startup_agents/{}", device.serial, attach::AGENT_LIB)),
                ),
            }
        }
        if !others.is_empty() {
            r.check(Mark::Note, format!("other startup agents in the app (left alone): {}", others.join(", ")), None);
        }
    }
    if running.is_empty() {
        let what = if of_package.is_empty() {
            "the app is not running; start it (or use --launch) and traffic-police attaches the agent"
        } else {
            "no capture runs in the app yet; traffic-police attaches the agent when it starts"
        };
        r.check(Mark::Note, what, None);
        return;
    }
    let pids: Vec<u32> = running.iter().map(|s| s.pid).collect();
    let frozen = adb.frozen_pids(id, &pids).await.unwrap_or_default();
    for socket in running {
        if frozen.contains(&socket.pid) {
            r.check(
                Mark::Note,
                format!(
                    "capture runs in pid {}, which Android froze (cached): its hooks read once it runs",
                    socket.pid
                ),
                None,
            );
            continue;
        }
        match traffic_police_backends::peek_hello(adb, device, socket).await {
            Ok(hello) => {
                r.check(
                    Mark::Ok,
                    format!(
                        "capture runs in {} (pid {}): {} mode, runtime {}",
                        hello.app.process, hello.app.pid, hello.runtime.mode, hello.runtime.version
                    ),
                    None,
                );
                for h in &hello.hooks {
                    let hits = h.hits.unwrap_or(0);
                    let what = format!(
                        "hook {}: {}{}{}",
                        h.target.as_deref().unwrap_or(&h.id),
                        h.status.replace('_', " "),
                        if hits > 0 { format!(" · {hits} call{}", plural(hits as usize)) } else { String::new() },
                        h.detail.as_deref().map_or(String::new(), |d| format!(" ({d})")),
                    );
                    let mark = match h.status.as_str() {
                        "installed" => Mark::Ok,
                        "pending" => Mark::Note,
                        _ => Mark::Warn,
                    };
                    let fix = match h.status.as_str() {
                        "method_not_found" | "class_not_found" if h.id.starts_with("grpc") => Some(
                            "a minified (R8) build renames gRPC; keep io.grpc.** in the debug build, or use library mode (TrafficPolice.grpcInterceptor())",
                        ),
                        "method_not_found" | "class_not_found" => Some(
                            "a minified (R8) build renames OkHttp; keep okhttp3.** in the debug build, or use library mode",
                        ),
                        "other_loader" => Some("a second OkHttp copy in another class loader is not captured"),
                        _ => None,
                    };
                    r.check(mark, what, fix);
                }
            }
            Err(e) => {
                r.check(Mark::Warn, format!("the capture socket in pid {} did not answer: {e}", socket.pid), None)
            }
        }
    }
}

fn depth_label(d: Depth) -> &'static str {
    match d {
        Depth::TrueColor => "24-bit color",
        Depth::Ansi256 => "256 colors",
        Depth::Ansi16 => "16 colors",
        Depth::Mono => "no color (NO_COLOR)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_client_versions() {
        let out = "Android Debug Bridge version 1.0.41\nVersion 35.0.2-12147458\nInstalled as /opt/adb\n";
        assert_eq!(client_version(out), Some(41));
        assert_eq!(client_version("nothing"), None);
    }

    #[test]
    fn it_says_where_sessions_are_kept_and_how_many() {
        let dir = std::env::temp_dir().join(format!("tp-doctor-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let says = |days: u32| {
            let mut r = Report::default();
            sessions_check(&mut r, days, Some(dir.clone()));
            assert_eq!(r.failures, 0);
            r.text
        };
        let shelf = traffic_police_core::kept::Shelf::new(dir.clone());
        let at = dir.display().to_string();
        assert!(
            says(7).contains(&format!("0 sessions kept in {at} (0 B), 7 days after the last use each")),
            "{}",
            says(7)
        );
        let kept = shelf.open("com.example.shop", Some("emulator-5554"), Default::default()).unwrap();
        assert!(
            says(1).contains(&format!("1 session kept in {at} (")) && says(1).contains("1 day after"),
            "{}",
            says(1)
        );
        assert!(says(0).contains("sessions are not kept when you quit"), "{}", says(0));
        drop(kept);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Until 2026-10-14 a config file with problems listed them without a fix, unlike every other
    /// failure.
    #[test]
    fn a_config_with_problems_says_what_to_do() {
        let mut settings = config::parse("[ui]\ntheme = \"loud\"\n");
        settings.path = Some("/home/me/.config/traffic-police/config.toml".into());
        let mut r = Report::default();
        config_check(&mut r, &settings);
        assert_eq!((r.failures, settings.problems.len()), (1, 1));
        let lines: Vec<&str> = r.text.lines().collect();
        assert_eq!(lines[0], "  ✗ /home/me/.config/traffic-police/config.toml: 1 problem; defaults apply to them");
        let page = "https://github.com/git-krishnabisht/traffic-police/blob/master/docs/guide/config.md";
        assert_eq!(lines[1], format!("      fix: fix the lines below; every setting, and what it takes: {page}"));
        assert_eq!(lines[2], format!("      {}", settings.problems[0]));
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn marks_count_and_fixes_are_indented() {
        let mut r = Report::default();
        r.section("Host");
        r.check(Mark::Ok, "fine", None);
        r.check(Mark::Fail, "broken", Some("mend it"));
        r.check(Mark::Warn, "odd", None);
        r.summary();
        assert_eq!((r.failures, r.warnings), (1, 1));
        assert_eq!(
            r.text,
            "Host\n  ✓ fine\n  ✗ broken\n      fix: mend it\n  ! odd\n\n1 problem and 1 warning found.\n"
        );
    }
}
