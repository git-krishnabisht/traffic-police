//! A session's capture (ARCHITECTURE.md §5.5). Each attached app has one, for as long as the UI
//! shows its session: it takes the UI's commands, says so when a capture stops with a bug, and
//! starts over when the app is picked once more (`A`) after its capture had ended, or did not find
//! what captures it.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use traffic_police_adb::Adb;
use traffic_police_core::SessionEvent;
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::session::StreamSink;
use traffic_police_core::store::SourceIds;

use crate::device::{Place, end_place, run_from};
use crate::{DeviceTarget, SessionTime};

/// How long a capture has to say goodbye before the next one starts anyway.
const GOODBYE: Duration = Duration::from_secs(3);

/// Captures an app until its session goes (its command sender drops) or says `Shutdown`. `again`
/// brings the app as it was picked once more: its capture starts over, into the same session and
/// with the latest pause and rules, once the one before has said goodbye and removed its forward.
/// A process that was captured before is gone on with where that ended. `time` is the session's,
/// which the reader of the device's log has too.
#[allow(clippy::too_many_arguments)]
pub async fn run_session(
    adb: Adb,
    mut target: DeviceTarget,
    ids: SourceIds,
    events: mpsc::Sender<Vec<SessionEvent>>,
    mut commands: mpsc::UnboundedReceiver<BackendCommand>,
    mut again: mpsc::UnboundedReceiver<DeviceTarget>,
    status: watch::Sender<ConnectionStatus>,
    log: Option<Arc<dyn StreamSink>>,
    time: SessionTime,
) {
    // the latest pause and rules, for a capture that starts over
    let mut carried: Vec<BackendCommand> = Vec::new();
    let mut may_start_over = true;
    let place = Place::new(time);
    loop {
        let (tx, rx) = mpsc::unbounded_channel();
        for c in &carried {
            let _ = tx.send(c.clone());
        }
        let mut capture = tokio::spawn(run_from(
            place.clone(),
            adb.clone(),
            target.clone(),
            ids.clone(),
            events.clone(),
            rx,
            status.clone(),
            log.clone(),
        ));
        let mut running = true;
        let next = loop {
            tokio::select! {
                cmd = commands.recv() => match cmd {
                    // the session went: the capture says goodbye and removes its forward
                    None | Some(BackendCommand::Shutdown) => {
                        let _ = tx.send(BackendCommand::Shutdown);
                        drop(tx);
                        if running {
                            let _ = capture.await;
                        }
                        return;
                    }
                    Some(c) => {
                        if matches!(c, BackendCommand::SetRecording(_) | BackendCommand::SetRules(_)) {
                            carried.retain(|k| std::mem::discriminant(k) != std::mem::discriminant(&c));
                            carried.push(c.clone());
                        }
                        let _ = tx.send(c);
                    }
                },
                t = again.recv(), if may_start_over => match t {
                    Some(t) => break t,
                    None => may_start_over = false,
                },
                // the capture ended by itself (a failure, another traffic-police took over): the
                // UI shows why. One that panicked (a bug) could not say why.
                ended = &mut capture, if running => {
                    running = false;
                    if ended.is_err_and(|e| e.is_panic()) {
                        end_place(&place, &events, &log, "the capture stopped with an internal error").await;
                        let why = "the capture stopped with an internal error (details in the log) · data kept";
                        status.send_replace(ConnectionStatus::Failed(why.into()));
                    }
                }
            }
        };
        tracing::info!(package = %next.package, serial = ?next.serial, attach = next.attach.is_some(), "capture starts over");
        let _ = tx.send(BackendCommand::Shutdown);
        drop(tx);
        if running && tokio::time::timeout(GOODBYE, &mut capture).await.is_err() {
            capture.abort();
        }
        target = next;
    }
}
