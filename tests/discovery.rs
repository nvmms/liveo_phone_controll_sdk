use liveo_phone_control_sdk::*;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[derive(Clone)]
struct Fake {
    name: &'static str,
    rows: Arc<Mutex<Result<Vec<Endpoint>>>>,
    calls: Arc<AtomicUsize>,
}
fn phone(state: State) -> Endpoint {
    Endpoint {
        serial: "serial".into(),
        name: "test".into(),
        state,
        transport: Some("42".into()),
    }
}
impl Fake {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            rows: Arc::new(Mutex::new(Ok(vec![phone(State::Ready)]))),
            calls: Default::default(),
        }
    }
    fn set(&self, rows: Result<Vec<Endpoint>>) {
        *self.rows.lock().unwrap() = rows;
    }
}
impl Adapter for Fake {
    fn name(&self) -> &str {
        self.name
    }
    fn discover(&self) -> Result<Vec<Endpoint>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.rows.lock().unwrap().clone()
    }
    fn connect(&self, _: &Endpoint) -> Result<Box<dyn Device>> {
        Ok(Box::new(TestDevice(self.name)))
    }
}
struct TestDevice(&'static str);
impl Device for TestDevice {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            foreground: true,
            ..Default::default()
        }
    }
    fn foreground_app(&mut self) -> Result<Option<String>> {
        Ok(Some(self.0.to_owned()))
    }
}
fn next(w: &Watcher) -> Update {
    w.events.recv_timeout(Duration::from_secs(3)).unwrap()
}

#[test]
fn explicit_registration_and_routing() {
    let a = Fake::new("A");
    let mut sdk = DeviceSdk::new();
    sdk.register(a.clone()).unwrap();
    assert!(sdk.register(a.clone()).is_err());
    assert!(sdk.register(Fake::new(" ")).is_err());
    sdk.register(Fake::new("B")).unwrap();
    assert_eq!(a.calls.load(Ordering::Relaxed), 0);
    let rows = sdk.discover();
    assert_eq!(rows.devices.len(), 2);
    for id in rows.devices.keys() {
        let mut d = sdk.connect(id).unwrap();
        assert_eq!(d.foreground_app().unwrap().unwrap(), id.adapter);
        assert!(matches!(d.screenshot(), Err(Error::Unsupported(_))));
        d.disconnect().unwrap();
    }
}

#[test]
fn connection_revalidates_selection() {
    let a = Fake::new("A");
    let mut sdk = DeviceSdk::new();
    sdk.register(a.clone()).unwrap();
    let id = sdk.discover().devices.into_keys().next().unwrap();
    a.set(Ok(vec![phone(State::Locked)]));
    assert!(matches!(sdk.connect(&id), Err(Error::NotReady(_))));
    a.set(Ok(vec![]));
    assert!(matches!(sdk.connect(&id), Err(Error::Disconnected)));
    a.set(Ok(vec![phone(State::Ready); 2]));
    assert!(sdk.discover().errors.contains_key("A"));
    assert!(matches!(sdk.connect(&id), Err(Error::Protocol(_))));
}

#[test]
fn watcher_differentiates_disconnect_failure_and_recovery() {
    let (a, b) = (Fake::new("A"), Fake::new("B"));
    let mut sdk = DeviceSdk::new();
    sdk.register(a.clone()).unwrap();
    sdk.register(b.clone()).unwrap();
    assert!(sdk.watch(Duration::ZERO).is_err());
    let w = sdk.watch(Duration::from_millis(15)).unwrap();
    let initial = next(&w);
    assert_eq!(initial.added.len(), 2);
    assert!(w.events.recv_timeout(Duration::from_millis(50)).is_err());
    a.set(Err(Error::Timeout));
    let failure = next(&w);
    assert_eq!(failure.snapshot.errors["A"], Error::Timeout);
    assert_eq!(failure.snapshot.devices.len(), 2);
    assert!(failure.removed.is_empty());
    b.set(Ok(vec![]));
    let removal = next(&w);
    assert_eq!(removal.removed[0].adapter, "B");
    a.set(Ok(vec![phone(State::Ready)]));
    let recovery = next(&w);
    assert!(recovery.snapshot.errors.is_empty());
    assert!(recovery.added.is_empty());
    a.set(Ok(vec![phone(State::Offline)]));
    assert_eq!(next(&w).changed[0].adapter, "A");
    a.set(Ok(vec![]));
    assert_eq!(next(&w).removed[0].adapter, "A");
    b.set(Ok(vec![phone(State::Ready)]));
    assert_eq!(next(&w).added[0].adapter, "B");
    w.stop();
    let calls = a.calls.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(a.calls.load(Ordering::Relaxed), calls);
}

#[test]
fn stopping_does_not_wait_for_poll_interval_or_consumer() {
    let mut sdk = DeviceSdk::new();
    sdk.register(Fake::new("mock")).unwrap();
    let w = sdk.watch(Duration::from_secs(60)).unwrap();
    next(&w);
    w.stop();
    let w = sdk.watch(Duration::from_millis(1)).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    w.stop();
}

#[cfg(all(feature = "android", feature = "ios"))]
#[test]
#[ignore = "Host-provided binaries; performs read-only discovery on local USB devices"]
fn external_discovery() {
    use std::env::var_os;
    let mut sdk = DeviceSdk::new();
    sdk.register(
        android::AndroidAdapter::new(var_os("TEST_ADB").unwrap())
            .unwrap()
            .with_scrcpy(var_os("TEST_SCRCPY").unwrap())
            .unwrap(),
    )
    .unwrap();
    sdk.register(
        ios::IosAdapter::new(var_os("TEST_IOS_HOST").unwrap())
            .unwrap()
            .with_bridge(var_os("TEST_IOS_BRIDGE").unwrap())
            .unwrap()
            .with_reader(var_os("TEST_IOS_READER").unwrap())
            .unwrap(),
    )
    .unwrap();
    let scan = sdk.discover();
    for name in ["android", "ios"] {
        println!(
            "{name}: {} endpoints",
            scan.devices.keys().filter(|id| id.adapter == name).count()
        );
    }
    assert_eq!(scan.errors, Default::default());
}
