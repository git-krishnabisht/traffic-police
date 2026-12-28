//! A backend that runs against the fake device, and the store its events go to, for the tests.

#![allow(dead_code)] // (each test program uses a part of it)

use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use traffic_police_backends::{DeviceTarget, run_device};
use traffic_police_core::backend::{BackendCommand, ConnectionStatus};
use traffic_police_core::store::SessionStore;
use traffic_police_fakeadb::FakeAdb;

pub struct Harness {
    pub store: SessionStore,
    pub events: mpsc::Receiver<Vec<traffic_police_core::SessionEvent>>,
    pub status: watch::Receiver<ConnectionStatus>,
    pub commands: Option<mpsc::UnboundedSender<BackendCommand>>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Harness {
    pub fn start(fake: &FakeAdb, target: DeviceTarget) -> Harness {
        let store = SessionStore::new();
        let (event_tx, events) = mpsc::channel(256);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(ConnectionStatus::Waiting(String::new()));
        let task =
            tokio::spawn(run_device(fake.client(), target, store.source_ids(), event_tx, cmd_rx, status_tx, None));
        Harness { store, events, status, commands: Some(cmd_tx), task }
    }

    /// Applies events until `done` holds; fails after 10 s with the status and what arrived.
    pub async fn until(&mut self, what: &str, done: impl Fn(&SessionStore, &ConnectionStatus) -> bool) {
        self.within(10, what, done).await;
    }

    pub async fn within(&mut self, seconds: u64, what: &str, done: impl Fn(&SessionStore, &ConnectionStatus) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            if done(&self.store, &self.status.borrow()) {
                return;
            }
            tokio::select! {
                batch = self.events.recv() => match batch {
                    Some(batch) => batch.into_iter().for_each(|e| self.store.apply(e)),
                    None => {
                        assert!(done(&self.store, &self.status.borrow()), "the backend ended before {what}: {:?}", *self.status.borrow());
                        return;
                    }
                },
                _ = self.status.changed() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    panic!("timed out waiting for {what}; status {:?}; {} requests", *self.status.borrow(), self.store.len());
                }
            }
        }
    }

    pub fn send(&self, cmd: BackendCommand) {
        self.commands.as_ref().expect("running").send(cmd).unwrap();
    }

    /// Quits as the UI does, and waits for the backend to finish.
    pub async fn quit(mut self) -> SessionStore {
        if let Some(c) = self.commands.take() {
            let _ = c.send(BackendCommand::Shutdown);
        }
        tokio::time::timeout(Duration::from_secs(5), &mut self.task).await.expect("the backend did not stop").unwrap();
        while let Ok(batch) = self.events.try_recv() {
            batch.into_iter().for_each(|e| self.store.apply(e));
        }
        self.store
    }
}

pub fn live(s: &ConnectionStatus) -> bool {
    matches!(s, ConnectionStatus::Live(_))
}
