use crate::{Device, Error, Result};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId {
    pub adapter: String,
    pub serial: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Ready,
    Offline,
    Unauthorized,
    Locked,
    DriverRequired,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub serial: String,
    pub name: String,
    pub state: State,
    /// A change invalidates the previous transport. Never reuse a session across reconnects.
    pub transport: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub endpoint: Endpoint,
}

/// Implement for each transport. Return Err on a failed scan, Ok([]) on a successful empty scan.
pub trait Adapter: Send + Sync {
    fn name(&self) -> &str;
    fn discover(&self) -> Result<Vec<Endpoint>>;
    fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Device>>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Discovery {
    pub devices: BTreeMap<DeviceId, DeviceInfo>,
    pub errors: BTreeMap<String, Error>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Update {
    /// Includes last known devices for failed adapters. Check errors for freshness.
    pub snapshot: Discovery,
    pub added: Vec<DeviceId>,
    pub changed: Vec<DeviceId>,
    pub removed: Vec<DeviceId>,
}

impl Discovery {
    fn diff(mut self, previous: &Discovery) -> Update {
        let mut update = Update::default();
        for (id, info) in &previous.devices {
            if self.errors.contains_key(&id.adapter) {
                self.devices.insert(id.clone(), info.clone());
            } else if !self.devices.contains_key(id) {
                update.removed.push(id.clone());
            }
        }
        for (id, info) in &self.devices {
            match previous.devices.get(id) {
                None => update.added.push(id.clone()),
                Some(old) if old != info => update.changed.push(id.clone()),
                _ => {}
            }
        }
        update.snapshot = self;
        update
    }
}

#[derive(Default, Clone)]
pub struct DeviceSdk {
    adapters: BTreeMap<String, Arc<dyn Adapter>>,
}

impl DeviceSdk {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, adapter: impl Adapter + 'static) -> Result<()> {
        let name = adapter.name().to_owned();
        if name.trim().is_empty() || self.adapters.contains_key(&name) {
            return Err(Error::Invalid("empty or duplicate adapter name"));
        }
        self.adapters.insert(name, Arc::new(adapter));
        Ok(())
    }

    /// One scan, no persistent workers. Each adapter fails independently.
    pub fn discover(&self) -> Discovery {
        let mut report = Discovery::default();
        thread::scope(|s| {
            let scans: Vec<_> = self
                .adapters
                .iter()
                .map(|(name, a)| (name, s.spawn(move || a.discover())))
                .collect();
            for (name, scan) in scans {
                let result = scan.join().unwrap_or(Err(Error::Protocol("adapter panic")));
                match result {
                    Err(e) => {
                        report.errors.insert(name.clone(), e);
                    }
                    Ok(rows) => {
                        let mut devices = BTreeMap::new();
                        for endpoint in rows {
                            let id = DeviceId {
                                adapter: name.clone(),
                                serial: endpoint.serial.clone(),
                            };
                            if id.serial.trim().is_empty() || devices.contains_key(&id) {
                                report.errors.insert(
                                    name.clone(),
                                    Error::Protocol("ambiguous device identity"),
                                );
                                break;
                            }
                            devices.insert(id.clone(), DeviceInfo { id, endpoint });
                        }
                        if !report.errors.contains_key(name) {
                            report.devices.append(&mut devices);
                        }
                    }
                }
            }
        });
        report
    }

    /// Resolve the selected device again before opening. Never auto-select another device.
    pub fn connect(&self, id: &DeviceId) -> Result<Box<dyn Device>> {
        let a = self
            .adapters
            .get(&id.adapter)
            .ok_or(Error::Invalid("unregistered adapter"))?;
        let mut matches = a.discover()?.into_iter().filter(|e| e.serial == id.serial);
        let endpoint = matches.next().ok_or(Error::Disconnected)?;
        if endpoint.serial.trim().is_empty() || matches.next().is_some() {
            return Err(Error::Protocol("ambiguous device identity"));
        }
        if endpoint.state != State::Ready {
            return Err(Error::NotReady("device"));
        }
        a.connect(&endpoint)
    }

    /// Initial snapshot immediately, then only changes (including failures/recovery).
    pub fn watch(&self, interval: Duration) -> Result<Watcher> {
        if interval.is_zero() {
            return Err(Error::Invalid("zero polling interval"));
        }
        let sdk = self.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let (stop, quit) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("device-discovery".into())
            .spawn(move || {
                let mut previous = Discovery::default();
                let mut first = true;
                loop {
                    let update = sdk.discover().diff(&previous);
                    if first || update.snapshot != previous {
                        let next = update.snapshot.clone();
                        match tx.try_send(update) {
                            Ok(()) => {
                                previous = next;
                                first = false;
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                            Err(mpsc::TrySendError::Full(_)) => {} // coalesce against last delivered snapshot
                        }
                    }
                    if !matches!(
                        quit.recv_timeout(interval),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })?;
        Ok(Watcher {
            events: rx,
            stop,
            handle: Some(handle),
        })
    }
}

pub struct Watcher {
    pub events: mpsc::Receiver<Update>,
    stop: mpsc::Sender<()>,
    handle: Option<thread::JoinHandle<()>>,
}
impl Watcher {
    /// Stop polling and wait for any scan already in progress.
    pub fn stop(mut self) {
        let _ = self.stop.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}
