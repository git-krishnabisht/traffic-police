//! Where a Flutter app's VM service is, and the connection to it: for a session, and for
//! `doctor`, which says what keeps one from being read.

use std::fmt;
use std::time::Duration;

use serde_json::json;
use tokio::net::TcpStream;
use tokio::time::Instant;
use traffic_police_adb::{Adb, AdbError, Device, StaticString};

use super::reader;
use super::vm::{Open, RpcError, Vm, ws_target};
use crate::device::{DeviceTarget, THAW, frozen, is_frozen};

/// How often a process without a log line is asked for the address.
const ASK_AGAIN: Duration = Duration::from_secs(5);

/// Where Flutter's Android engine keeps the address of the VM service, in the app
/// (`observatoryUri` up to Flutter 3.7).
const ENGINE: &str = "io.flutter.embedding.engine.FlutterJNI";
const ADDRESS_FIELDS: [&str; 2] = ["vmServiceUri", "observatoryUri"];

const CABLE: &str = "check that the device is still connected";
const BUILD: &str = "flutter mode needs a debug or profile build of a Flutter app";
const RESTART: &str = "if it stays so, restart the app, and the Flutter tool that runs it if there is one";

/// What keeps an app from being read (for now), and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    pub what: String,
    pub fix: &'static str,
}

impl Trouble {
    fn new(what: String, fix: &'static str) -> Trouble {
        Trouble { what, fix }
    }
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.what, self.fix)
    }
}

/// The last VM service address a process logged, from its logcat lines (`None` once it said it
/// stopped). Matches Dart ≥ 2.17's text and the older `Observatory listening on`.
pub fn vm_service_uri(log: &str) -> Option<String> {
    let mut found = None;
    for line in log.lines() {
        if line.contains("no longer listening") {
            found = None;
            continue;
        }
        let Some(i) = line.find(" listening on ") else { continue };
        if !(line[..i].ends_with("The Dart VM service is") || line[..i].ends_with("Observatory")) {
            continue;
        }
        let rest = &line[i + " listening on ".len()..];
        let uri: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || ":/=_-.[]".contains(*c)).collect();
        if uri.starts_with("http") || uri.starts_with("//") {
            found = Some(uri);
        }
    }
    found
}

/// The pid of the target's process, if it runs.
pub(super) async fn find_pid(
    adb: &Adb,
    device: &Device,
    target: &DeviceTarget,
    not: Option<u32>,
) -> Result<Option<u32>, AdbError> {
    if let Some(pid) = target.pid {
        let out = adb.shell(device.transport_id, &format!("test -d /proc/{pid} && echo up")).await?;
        return Ok(out.stdout_text().contains("up").then_some(pid));
    }
    let name = target.process.as_deref().unwrap_or(&target.package);
    let out = adb.shell(device.transport_id, &format!("pidof {}", traffic_police_adb::quote(name))).await?;
    let pids = out.stdout_text();
    Ok(pids.split_whitespace().filter_map(|p| p.parse::<u32>().ok()).filter(|p| Some(*p) != not).max())
}

/// Where an app's VM service may be.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Address {
    uri: String,
    /// The log gives an address on the device. The app itself gives, while a Flutter tool runs
    /// it, the tool's DDS on this computer.
    maybe_here: bool,
}

/// Looks for the app's VM service, and connects to it.
pub(super) struct Finder {
    adb: Adb,
    /// The process to read.
    pub name: String,
    /// The process and the address that worked last: its log line may be gone by the next time.
    known: Option<(u32, Address)>,
    /// The address that did not open last.
    failed: Option<Address>,
    /// The process that was asked for its address, when, and what there was to say about it.
    asked: Option<(u32, Instant, Trouble)>,
}

impl Finder {
    pub fn new(adb: &Adb, target: &DeviceTarget) -> Finder {
        let name = target.process.as_ref().unwrap_or(&target.package).clone();
        Finder { adb: adb.clone(), name, known: None, failed: None, asked: None }
    }

    /// The connection to the process's VM service, and whether it goes through a Flutter tool's
    /// DDS on this computer.
    pub async fn connect(&mut self, device: &Device, pid: u32) -> Result<(Vm, bool), Trouble> {
        let address = self.address(device, pid).await?;
        match self.open(device, &address).await {
            Ok(vm) => {
                self.failed = None;
                self.known = Some((pid, address));
                Ok(vm)
            }
            Err(what) => {
                self.failed = Some(address);
                Err(Trouble::new(what, RESTART))
            }
        }
    }

    /// Where the app's VM service is: from its log, else where it was before, else from the app
    /// itself. A busy phone's log loses the line in a minute, and until 0.5.2 that was the end of
    /// it. An address that did not open is not tried again before the app was asked.
    async fn address(&mut self, device: &Device, pid: u32) -> Result<Address, Trouble> {
        let unreachable = |e: AdbError| Trouble::new(format!("{}: {e}", device.label()), CABLE);
        // the filter runs on the device: its whole log can be 16 MB
        let log = format!("logcat -d -v brief --pid={pid} | grep -F ' listening on '");
        let log = self.adb.shell(device.transport_id, &log).await.map_err(unreachable)?;
        if is_frozen(&self.adb, device, pid).await {
            return Err(Trouble::new(frozen(&self.name, pid), THAW));
        }
        let logged = vm_service_uri(&log.stdout_text()).map(|uri| Address { uri, maybe_here: false });
        let known = self.known.as_ref().filter(|(p, _)| *p == pid).map(|(_, a)| a.clone());
        for a in [&logged, &known].into_iter().flatten() {
            if self.failed.as_ref() != Some(a) {
                return Ok(a.clone());
            }
        }
        if !self.asked.as_ref().is_some_and(|(p, at, _)| *p == pid && at.elapsed() < ASK_AGAIN) {
            let said = self.adb.static_string(device.transport_id, pid, ENGINE, &ADDRESS_FIELDS).await;
            let who = format!("{} (pid {pid})", self.name);
            let (what, fix) = match said {
                Ok(StaticString::Value(uri)) => {
                    tracing::info!(pid, "the app gave its VM service's address (its log has none that works)");
                    let trouble = Trouble::new(format!("{who} gave {uri}, which does not open"), RESTART);
                    self.asked = Some((pid, Instant::now(), trouble));
                    return Ok(Address { uri, maybe_here: true });
                }
                Ok(StaticString::NoClass) => (
                    "has not loaded Flutter",
                    "open its Flutter part, or use library or attach mode if it is not a Flutter app",
                ),
                Ok(StaticString::Unset) => ("runs Flutter without a Dart VM service so far", BUILD),
                Ok(StaticString::Busy) => (
                    "has no Dart VM service address left in the log, and a debugger attached to it keeps it from telling",
                    "detach the debugger, or restart the app",
                ),
                Err(AdbError::Fail(_)) => ("is not debuggable", BUILD),
                Err(e) => return Err(unreachable(e)),
            };
            self.asked = Some((pid, Instant::now(), Trouble::new(format!("{who} {what}"), fix)));
        }
        // nothing better than one that did not open: again
        logged.or(known).ok_or_else(|| self.asked.as_ref().expect("just asked").2.clone())
    }

    /// Connects to the VM service: on the device or, when a Flutter tool runs the app, through the
    /// tool's DDS on this computer (true).
    async fn open(&self, device: &Device, address: &Address) -> Result<(Vm, bool), String> {
        let on_device = async {
            let (_, port, path) =
                ws_target(&address.uri).ok_or_else(|| format!("cannot read its address {}", address.uri))?;
            // straight through adb: no forward that a killed traffic-police would leave behind
            let stream = self.adb.open_service(device.transport_id, &format!("tcp:{port}")).await;
            let stream = stream.map_err(|e| e.to_string())?;
            Vm::open(stream, &format!("127.0.0.1:{port}"), &path).await.map_err(|e| e.to_string())
        };
        let dds = match on_device.await {
            Ok(Open::Vm(vm)) => return Ok((vm, false)),
            Ok(Open::Redirect(to)) => to,
            Err(_) if address.maybe_here => address.uri.clone(),
            Err(e) => return Err(format!("cannot reach the Dart VM service: {e}")),
        };
        let here = async {
            let (host, port, path) = ws_target(&dds).ok_or("its address does not read")?;
            let stream = TcpStream::connect((host.as_str(), port)).await.map_err(|e| e.to_string())?;
            let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
            Vm::open(stream, &authority, &path).await.map_err(|e| e.to_string())
        };
        match here.await {
            Ok(Open::Vm(vm)) => Ok((vm, true)),
            Ok(Open::Redirect(again)) => Err(format!("redirected twice ({again})")),
            Err(e) => Err(format!("cannot reach the Dart VM service through DDS at {dds}: {e}")),
        }
    }
}

/// An app's VM service as `doctor` finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The app's Dart version.
    pub dart: String,
    /// Read through the DDS of a Flutter tool on this computer.
    pub through_a_tool: bool,
    /// What keeps its requests from being read, if anything does.
    pub trouble: Option<Trouble>,
}

/// Finds the app's VM service as a session does, and asks what it is; nothing changes in the
/// app. `None` when the app does not run.
pub async fn check(adb: &Adb, device: &Device, target: &DeviceTarget) -> Result<Option<Service>, Trouble> {
    let pid = find_pid(adb, device, target, None).await;
    let Some(pid) = pid.map_err(|e| Trouble::new(format!("{}: {e}", device.label()), CABLE))? else {
        return Ok(None);
    };
    let mut finder = Finder::new(adb, target);
    let (mut vm, through_a_tool) = match finder.connect(device, pid).await {
        Ok(found) => found,
        // the log's address may be an older process's: a session asks the app next, too
        Err(_) if finder.failed.is_some() => finder.connect(device, pid).await?,
        Err(e) => return Err(e),
    };
    let service = ask(&mut vm).await;
    vm.close().await;
    let (dart, trouble) =
        service.map_err(|e| Trouble::new(format!("its Dart VM service did not answer: {e}"), RESTART))?;
    Ok(Some(Service { dart, through_a_tool, trouble }))
}

/// The app's Dart version, and what keeps its requests from being read.
async fn ask(vm: &mut Vm) -> Result<(String, Option<Trouble>), RpcError> {
    let info = vm.call("getVM", json!({}), Duration::from_secs(5)).await?;
    let dart = info["version"].as_str().and_then(|v| v.split_whitespace().next()).unwrap_or("?").to_string();
    let mut trouble = Trouble::new(
        "none of its isolates has dart:io's HTTP profile".into(),
        "it is there once the app's Dart code runs: open the app, and run doctor again",
    );
    for isolate in info["isolates"].as_array().map(Vec::as_slice).unwrap_or_default() {
        match vm.call(reader::VERSION, json!({ "isolateId": isolate["id"] }), Duration::from_secs(2)).await {
            Ok(version) => return Ok((dart, reader::too_old(&version))),
            Err(RpcError::Timeout) => {
                trouble = Trouble::new(
                    "its isolates do not answer: they are busy, or paused in a debugger".into(),
                    "let the app go on in the debugger; its requests are read from then on",
                );
            }
            Err(RpcError::Rpc(..)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok((dart, Some(trouble)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_address_a_process_logged() {
        let log = "\
10-07 16:40:01.000 I/flutter ( 4321): Observatory listening on http://127.0.0.1:40001/AAAAAAAAAAA=/
10-07 16:45:12.345 I/flutter ( 4321): The Dart VM service is listening on http://127.0.0.1:43217/Wq9tyH3o9fo=/
10-07 16:45:13.000 I/flutter ( 4321): some app output mentioning listening on http://example.com/
";
        assert_eq!(vm_service_uri(log).as_deref(), Some("http://127.0.0.1:43217/Wq9tyH3o9fo=/"));
        let stopped = format!(
            "{log}10-07 16:50:00.000 I/flutter ( 4321): Dart VM service no longer listening on http://127.0.0.1:43217/Wq9tyH3o9fo=/\n"
        );
        assert_eq!(vm_service_uri(&stopped), None);
        assert_eq!(
            vm_service_uri("I/flutter ( 1): The Dart VM service is listening on http://[::1]:8181/abc=/").as_deref(),
            Some("http://[::1]:8181/abc=/")
        );
    }
}
