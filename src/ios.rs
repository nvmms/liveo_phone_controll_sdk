//! External JSON-line USB capture host, optional touch bridge and accessibility provider.
use crate::{
    process::{
        self,
        json::{Packet, Pipe},
    },
    *,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct IosAdapter {
    host: PathBuf,
    bridge: Option<PathBuf>,
    reader: Option<PathBuf>,
}
impl IosAdapter {
    pub fn new(mirror_host: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            host: process::file(&mirror_host.into())?,
            bridge: None,
            reader: None,
        })
    }
    pub fn with_bridge(mut self, path: impl Into<PathBuf>) -> Result<Self> {
        self.bridge = Some(process::file(&path.into())?);
        Ok(self)
    }
    pub fn with_reader(mut self, path: impl Into<PathBuf>) -> Result<Self> {
        self.reader = Some(process::file(&path.into())?);
        Ok(self)
    }
    fn host(&self) -> Result<Pipe> {
        Pipe::open(&mut process::command(&self.host), true)
    }
}

fn identity(s: &str) -> Result<String> {
    let value = if s.len() == 25 && s.as_bytes()[8] == b'-' {
        s.replacen('-', "", 1)
    } else {
        s.to_owned()
    };
    if !matches!(value.len(), 24 | 40) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Protocol("USB identity"));
    }
    Ok(value.to_ascii_uppercase())
}
fn devices(value: &Value) -> Result<Vec<Endpoint>> {
    if value["busy"] == true {
        return Err(Error::NotReady("USB busy"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = vec![];
    for row in value["devices"]
        .as_array()
        .ok_or(Error::Protocol("devices"))?
    {
        let raw = row["id"].as_str().ok_or(Error::Protocol("device ID"))?;
        let serial = identity(raw)?;
        if !seen.insert(serial.clone()) {
            continue;
        }
        let state = if row["ready"] == true {
            State::Ready
        } else if row["driverIssue"] == true {
            State::DriverRequired
        } else if row["paired"] == true {
            State::Locked
        } else {
            State::Unauthorized
        };
        out.push(Endpoint {
            serial,
            name: row["name"].as_str().unwrap_or("iPhone").to_owned(),
            state,
            transport: Some(raw.to_owned()),
        });
    }
    Ok(out)
}
impl Adapter for IosAdapter {
    fn name(&self) -> &str {
        "ios"
    }
    fn discover(&self) -> Result<Vec<Endpoint>> {
        devices(&self.host()?.request(json!({"cmd":"devices"}), 10)?.header)
    }
    fn connect(&self, e: &Endpoint) -> Result<Box<dyn Device>> {
        let raw = e.transport.as_deref().unwrap_or(&e.serial);
        if identity(raw)? != e.serial {
            return Err(Error::Protocol("USB identity mismatch"));
        }
        Ok(Box::new(Phone {
            config: self.clone(),
            udid: raw.to_owned(),
            connecting: None,
            bridge: None,
            host: None,
            mirror_error: None,
            geometry: None,
            mux: 0,
            reader_mux: Arc::default(),
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    w: u32,
    h: u32,
    rotation: i64,
}
impl Geometry {
    fn matches_preview(self, scaled: Geometry) -> bool {
        // Allow the host to round down or align the short side to even pixels.
        scaled.rotation == self.rotation
            && scaled.w <= self.w
            && scaled.h <= self.h
            && (scaled.w * self.h).abs_diff(scaled.h * self.w) <= 2 * self.w.max(self.h)
    }
    fn map(self, p: Point) -> Result<(f64, f64)> {
        if p.x >= self.w || p.y >= self.h {
            return Err(Error::Invalid("touch position"));
        }
        let (x, y) = (p.x as f64 / self.w as f64, p.y as f64 / self.h as f64);
        Ok(match self.rotation {
            1 => (y, 1. - x),
            2 => (1. - x, 1. - y),
            3 => (1. - y, x),
            -1 if self.w > self.h => (1. - y, x),
            _ => (x, y),
        })
    }
}
fn decode(packet: Packet) -> Result<Option<(Geometry, Frame)>> {
    let h = &packet.header;
    let n = h["bytes"]
        .as_u64()
        .ok_or(Error::Protocol("missing frame size"))?;
    if n != packet.body.len() as u64 {
        return Err(Error::Protocol("frame size"));
    }
    if n == 0 {
        return Ok(None);
    }
    let width = h["width"].as_u64().unwrap_or(0);
    let height = h["height"].as_u64().unwrap_or(0);
    let rotation = h["orientation"].as_i64().unwrap_or(-1);
    if width > 8192 || height > 8192 || width * height * 4 != n || !(-1..=3).contains(&rotation) {
        return Err(Error::Protocol("BGRA geometry"));
    }
    let g = Geometry {
        w: width as u32,
        h: height as u32,
        rotation,
    };
    Ok(Some((
        g,
        Frame {
            width: g.w,
            height: g.h,
            bytes: packet.body,
            format: Format::Bgra,
        },
    )))
}

struct IosForeground {
    path: PathBuf,
    udid: String,
    mux: Arc<AtomicU16>,
    connection: Option<(u16, Pipe)>,
    sequence: u64,
}
impl IosForeground {
    fn query(&mut self, stop: &AtomicBool) -> Result<Option<String>> {
        let port = self.mux.load(Ordering::Acquire);
        let first = self.connection.as_ref().is_none_or(|(old, _)| *old != port);
        if first {
            self.connection = None;
            let reader = open_reader(&self.path, &self.udid, port)?;
            // Opening the reader already triggers one foreground observation.
            self.connection = Some((port, reader));
        }
        let (_, reader) = self.connection.as_mut().unwrap();
        if !first {
            self.sequence += 1;
            reader.send(
                &json!({"cmd":"refreshForeground","refreshId":self.sequence}),
                false,
            )?;
        }
        let deadline = Instant::now() + Duration::from_secs(if first { 20 } else { 5 });
        loop {
            let event = process::receive_until(stop, deadline, |timeout| {
                if self.mux.load(Ordering::Acquire) != port {
                    return Err(Error::NotReady("foreground transport changed"));
                }
                reader.recv(timeout)
            })?
            .header;
            if self.mux.load(Ordering::Acquire) != port || event["event"] != "foreground" {
                return Err(Error::NotReady("foreground reader"));
            }
            // The reader also emits periodic observations and may retry an
            // ambiguous result. Never consume these as a new query's answer.
            if !first && event["refreshId"].as_u64() != Some(self.sequence) {
                continue;
            }
            if event["uncertain"] == true {
                return Ok(None);
            }
            let app = event["appId"]
                .as_str()
                .ok_or(Error::Protocol("foreground ID"))?;
            return Ok((!app.is_empty()).then(|| app.to_owned()));
        }
    }
}
impl ForegroundReader for IosForeground {
    fn sample(&mut self, stop: &AtomicBool) -> Result<Option<String>> {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Disconnected);
        }
        let result = self.query(stop);
        if result.is_err() {
            self.connection = None;
        }
        result
    }
}

fn open_reader(path: &Path, udid: &str, port: u16) -> Result<Pipe> {
    let mut reader = Pipe::open(
        process::command(path).args(["--foreground", "--visible-nodes"]),
        false,
    )?;
    reader.send(&json!({"udid":udid,"muxPort":port}), false)?;
    Ok(reader)
}

struct Phone {
    config: IosAdapter,
    udid: String,
    // Release touch before closing the shared USB capture.
    connecting: Option<(Bridge, Instant)>,
    bridge: Option<Bridge>,
    host: Option<Pipe>,
    mirror_error: Option<String>,
    geometry: Option<Geometry>,
    mux: u16,
    reader_mux: Arc<AtomicU16>,
}
impl Phone {
    fn fetch(&mut self, force: bool, edge: u32) -> Result<Option<(Geometry, Frame)>> {
        let host = self
            .host
            .as_mut()
            .ok_or(Error::NotReady("start mirror first"))?;
        let packet = host.request_with_detail(
            json!({"cmd":"frame","force":force,"maxWidth":edge,"maxHeight":edge}),
            10,
            &mut self.mirror_error,
        )?;
        self.mux = packet.header["muxPort"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(0);
        self.reader_mux.store(self.access_port(), Ordering::Release);
        decode(packet)
    }
    fn read(&mut self, force: bool) -> Result<Option<Frame>> {
        let Some((g, f)) = self.fetch(force, 0)? else {
            return Ok(None);
        };
        if self.geometry != Some(g) {
            self.clear_control();
            self.geometry = Some(g);
        }
        Ok(Some(f))
    }
    fn preview(&mut self, edge: u32) -> Result<Option<PreviewFrame>> {
        let Some(native) = self.geometry.filter(|g| edge > 0 && edge < g.w.max(g.h)) else {
            return self.read(false).map(|f| f.map(Into::into));
        };
        let Some((geometry, frame)) = self.fetch(false, edge)? else {
            return Ok(None);
        };
        if !native.matches_preview(geometry) {
            // Never apply an old touch transform to a newly rotated frame.
            self.clear_control();
            self.geometry = None;
            return self.read(true).map(|f| f.map(Into::into));
        }
        Ok(Some(PreviewFrame {
            frame,
            native_width: native.w,
            native_height: native.h,
        }))
    }
    fn clear_control(&mut self) {
        self.reader_mux.store(self.mux, Ordering::Release);
        self.connecting = None;
        self.bridge = None;
    }
    fn access_port(&self) -> u16 {
        self.bridge
            .as_ref()
            .and_then(|b| b.shared_mux)
            .unwrap_or(self.mux)
    }
    fn access(&self) -> Result<(Pipe, Option<String>)> {
        let path = self
            .config
            .reader
            .as_ref()
            .ok_or(Error::Unsupported("accessibility provider"))?;
        let reader = open_reader(path, &self.udid, self.access_port())?;
        let event = reader.recv(Duration::from_secs(20))?.header;
        if event["event"] != "foreground" || event["uncertain"] == true {
            return Err(Error::NotReady("foreground"));
        }
        let app = event["appId"]
            .as_str()
            .ok_or(Error::Protocol("foreground ID"))?;
        Ok((reader, (!app.is_empty()).then(|| app.to_owned())))
    }
    fn control(&mut self, op: impl FnOnce(&mut Bridge) -> Result<()>) -> Result<()> {
        let bridge = self
            .bridge
            .as_mut()
            .ok_or(Error::NotReady("control disabled"))?;
        let result = bridge.drain().and_then(|_| op(bridge));
        if !matches!(
            result,
            Ok(()) | Err(Error::Unsupported(_)) | Err(Error::Invalid(_))
        ) {
            self.clear_control();
        } else {
            self.reader_mux.store(self.access_port(), Ordering::Release);
        }
        result
    }
}
impl Device for Phone {
    fn capabilities(&self) -> Capabilities {
        let b = self.bridge.as_ref();
        Capabilities {
            control: self.config.bridge.is_some(),
            mirror: true,
            screenshot: true,
            touch: b.is_some(),
            keys: b.is_some_and(|v| v.keyboard),
            input_text: b.is_some_and(|v| v.paste),
            foreground: self.config.reader.is_some(),
            nodes: self.config.reader.is_some() && self.geometry.is_some(),
            ..Default::default()
        }
    }
    fn mirror_error(&self) -> Option<&str> {
        self.mirror_error.as_deref()
    }
    fn start_mirror(&mut self) -> Result<()> {
        if self.host.is_none() {
            self.mirror_error = None;
            let mut host = self.config.host()?;
            host.request_with_detail(
                json!({"cmd":"open","id":self.udid}),
                70,
                &mut self.mirror_error,
            )?;
            self.host = Some(host);
        }
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<Frame>> {
        let result = self.read(false);
        if result.is_err() {
            let _ = self.stop_mirror();
        }
        result
    }
    fn next_preview(&mut self, max_edge: u32) -> Result<Option<PreviewFrame>> {
        let result = self.preview(max_edge);
        if result.is_err() {
            let _ = self.stop_mirror();
        }
        result
    }
    fn stop_mirror(&mut self) -> Result<()> {
        self.mux = 0;
        self.clear_control();
        self.geometry = None;
        if let Some(mut host) = self.host.take() {
            host.request(json!({"cmd":"quit"}), 65)?;
        }
        Ok(())
    }
    fn screenshot(&mut self) -> Result<Frame> {
        let temporary = self.host.is_none();
        self.start_mirror()?;
        let start = Instant::now();
        let result = loop {
            match self.read(true) {
                Ok(Some(frame)) => break Ok(frame),
                Err(e) => break Err(e),
                Ok(None) if start.elapsed() > Duration::from_secs(60) => break Err(Error::Timeout),
                Ok(None) => thread::sleep(Duration::from_millis(50)),
            }
        };
        if temporary || result.is_err() {
            self.stop_mirror()?;
        }
        result
    }
    fn foreground_app(&mut self) -> Result<Option<String>> {
        Ok(self.access()?.1)
    }
    fn foreground_reader(&self) -> Result<Box<dyn ForegroundReader>> {
        let path = self
            .config
            .reader
            .clone()
            .ok_or(Error::Unsupported("accessibility provider"))?;
        self.reader_mux.store(self.access_port(), Ordering::Release);
        Ok(Box::new(IosForeground {
            path,
            udid: self.udid.clone(),
            mux: self.reader_mux.clone(),
            connection: None,
            sequence: 0,
        }))
    }
    fn nodes(&mut self) -> Result<Snapshot> {
        let g = self.geometry.ok_or(Error::NotReady("first frame"))?;
        let (mut reader, app) = self.access()?;
        let app = app.ok_or(Error::NotReady("provider does not expose the current app"))?;
        reader.send(&json!({"id":1,"appId":app,"width":g.w,"height":g.h}), false)?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let v = reader
                .recv(deadline.saturating_duration_since(Instant::now()))?
                .header;
            if v["event"] == "foreground" && v["appId"] == app {
                continue;
            }
            return parse_snapshot(v, &app);
        }
    }
    fn set_control(&mut self, enabled: bool) -> Result<()> {
        if !enabled {
            self.clear_control();
            return Ok(());
        }
        while !self.poll_enable_control()? {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
    fn poll_enable_control(&mut self) -> Result<bool> {
        if self.bridge.is_some() {
            self.control(|_| Ok(()))?;
            return Ok(true);
        }
        let geometry = self.geometry.ok_or(Error::NotReady("first frame"))?;
        if let Some((mut bridge, deadline)) = self.connecting.take() {
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            if bridge.poll_ready(&self.udid, geometry)? {
                self.bridge = Some(bridge);
                self.reader_mux.store(self.access_port(), Ordering::Release);
                return Ok(true);
            }
            self.connecting = Some((bridge, deadline));
            return Ok(false);
        }
        let path = self
            .config
            .bridge
            .as_ref()
            .ok_or(Error::Unsupported("USB touch bridge"))?;
        let bridge = Bridge::start(path, &self.udid, geometry, self.mux)?;
        self.connecting = Some((bridge, Instant::now() + Duration::from_secs(360)));
        Ok(false)
    }
    fn touch(&mut self, phase: Touch, p: Point) -> Result<()> {
        let geometry = self.geometry.ok_or(Error::NotReady("first frame"))?;
        let (x, y) = geometry.map(p)?;
        self.control(|b| {
            // Universal HID does not carry a starting edge. Indigo needs the
            // same edgeSwipe route on every report, including release.
            let route = match (phase, b.held) {
                (Touch::Down, None) if p.y * 200 >= geometry.h * 199 => TouchRoute::Edge,
                (Touch::Down, None) => TouchRoute::Regular,
                (Touch::Move | Touch::Up, Some(route)) => route,
                _ => return Err(Error::Invalid("touch sequence")),
            };
            let action = match phase {
                Touch::Down => "down",
                Touch::Move => "move",
                Touch::Up => "up",
            };
            let mut contact =
                json!({"pointerId":0,"action":action,"normalizedX":x,"normalizedY":y});
            if matches!(route, TouchRoute::Edge) {
                contact["edgeSwipe"] = json!(true);
            }
            b.send(json!({"kind":"touch_batch","points":[contact]}))?;
            b.held = (phase != Touch::Up).then_some(route);
            Ok(())
        })
    }
    fn press_key(&mut self, key: Key) -> Result<()> {
        self.control(|b| {
            let code = match key {
                Key::Enter => 40,
                Key::Backspace => 42,
                Key::Tab => 43,
                Key::Space => 44,
                Key::Right => 79,
                Key::Left => 80,
                Key::Down => 81,
                Key::Up => 82,
                _ => return Err(Error::Unsupported("navigation key")),
            };
            b.tap_key(code, None)
        })
    }
    fn type_key(&mut self, key: Keystroke) -> Result<()> {
        let modifier = if key.ctrl {
            Some(0xe3) // Command
        } else if key.shift {
            Some(0xe1)
        } else {
            None
        };
        self.control(|b| b.tap_key(key.usage, modifier))
    }
    fn input_text(&mut self, text: &str) -> Result<()> {
        self.control(|b| b.input(text))
    }
}

fn parse_snapshot(v: Value, app: &str) -> Result<Snapshot> {
    if v["event"] != "nodes"
        || v["appId"] != app
        || v["id"] != 1
        || v["stale"] != false
        || v["blocked"] == true
        || v.get("error").is_some()
    {
        return Err(Error::NotReady("missing or stale accessibility data"));
    }
    let mut nodes = vec![];
    for item in v["nodes"].as_array().ok_or(Error::Protocol("nodes"))? {
        let obj = item.as_object().ok_or(Error::Protocol("node"))?;
        let field = |k: &str| item[k].as_str().unwrap_or_default().to_owned();
        let bounds = item["frame"].as_array().and_then(|a| {
            a.iter()
                .map(Value::as_f64)
                .collect::<Option<Vec<_>>>()?
                .try_into()
                .ok()
        });
        let attributes = obj
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string()),
                )
            })
            .collect();
        nodes.push(Node {
            parent: None,
            role: field("role"),
            label: field("label"),
            bounds,
            attributes,
        });
    }
    Ok(Snapshot {
        nodes,
        partial: v["partial"].as_bool().unwrap_or(true),
        raw: serde_json::to_vec(&v).map_err(|_| Error::Protocol("nodes"))?,
    })
}

#[derive(Clone, Copy)]
enum TouchRoute {
    Regular,
    Edge,
}

struct Bridge {
    pipe: Pipe,
    generation: u64,
    seq: u64,
    keyboard: bool,
    paste: bool,
    held: Option<TouchRoute>,
    shared_mux: Option<u16>,
}
fn ready(v: &Value, id: &str) -> Result<(u64, bool, bool)> {
    let caps = v["capabilities"]
        .as_array()
        .ok_or(Error::Protocol("USB capabilities"))?;
    let has = |s: &str| caps.iter().any(|c| c == s);
    let generation = v["generation"].as_u64().unwrap_or(0);
    if v["transport"] != "usb"
        || identity(v["udid"].as_str().unwrap_or(""))? != id
        || generation == 0
        || v["protocol"] != 2
        || !has("iphoneMirror.usb_touch.v2")
        || v["authMode"] == "mediastream"
        || v["gateOpen"] != true
    {
        return Err(Error::NotReady("USB identity, protocol or authorization"));
    }
    let keys = has("iphoneMirror.usb_keyboard.v1");
    Ok((
        generation,
        keys,
        keys && v["authMode"] != "indigo" && has("iphoneMirror.clipboard.rpc.v1"),
    ))
}
impl Bridge {
    fn start(path: &Path, udid: &str, g: Geometry, mux: u16) -> Result<Self> {
        let dir = path.parent().ok_or(Error::Invalid("bridge directory"))?;
        let id = identity(udid)?;
        let mut target = udid.to_owned();
        if target.len() == 24 {
            target.insert(8, '-');
        }
        let mut cmd = process::command(path);
        cmd.current_dir(dir).args([
            "--usb",
            "--rate-hz",
            "120",
            "--udid",
            &target,
            "--preview-size",
            &g.w.to_string(),
            &g.h.to_string(),
        ]);
        let mut paths = vec![dir.to_owned(), dir.join("_internal")];
        if let Some(parent) = dir.parent() {
            paths.push(parent.to_owned());
        }
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        cmd.env(
            "PATH",
            std::env::join_paths(paths).map_err(|_| Error::Invalid("bridge PATH"))?,
        );
        for (k, _) in std::env::vars_os() {
            let key = k.to_string_lossy().to_uppercase();
            if key.starts_with("IPHONE_MIRROR_CAPTURE_MUX_")
                || key == "IPHONE_MIRROR_USB_MUX_RESUME"
            {
                cmd.env_remove(k);
            }
        }
        if mux > 0 {
            cmd.env(
                format!("IPHONE_MIRROR_CAPTURE_MUX_{id}"),
                format!("127.0.0.1:{mux}"),
            );
        }
        Ok(Self {
            pipe: Pipe::open(&mut cmd, false)?,
            generation: 0,
            seq: 0,
            keyboard: false,
            paste: false,
            held: None,
            shared_mux: None,
        })
    }
    fn poll_ready(&mut self, udid: &str, g: Geometry) -> Result<bool> {
        // Drain at most one pipe buffer, leaving time for capture and stop.
        for _ in 0..8 {
            let event = match self.pipe.recv(Duration::ZERO) {
                Ok(packet) => packet.header,
                Err(Error::Timeout) => return Ok(false),
                Err(e) => return Err(e),
            };
            if event["event"] == "ready" {
                (self.generation, self.keyboard, self.paste) = ready(&event, &identity(udid)?)?;
                if event["capabilities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == "iphoneMirror.touch_display_preview.v1")
                {
                    self.send(json!({"kind":"touch_display_preview","width":g.w.min(g.h),"height":g.w.max(g.h)}))?;
                }
                return Ok(true);
            }
            self.event(&event)?;
        }
        Ok(false)
    }
    fn event(&mut self, v: &Value) -> Result<()> {
        match v["event"].as_str() {
            Some("error" | "user_action_required" | "ready") | None => {
                return Err(Error::NotReady("USB bridge session"));
            }
            Some("status") if v["code"] == "terminated" || v["code"] == "recovery_triggered" => {
                return Err(Error::Disconnected);
            }
            _ => {}
        }
        if v["event"] == "capture_mux_shared" || v["code"] == "capture_mux_ready" {
            self.shared_mux = v["address"]
                .as_str()
                .and_then(|s| s.strip_prefix("127.0.0.1:"))
                .and_then(|s| s.parse().ok())
                .filter(|p| *p != 0);
        }
        Ok(())
    }
    fn drain(&mut self) -> Result<()> {
        loop {
            match self.pipe.recv(Duration::ZERO) {
                Ok(p) => self.event(&p.header)?,
                Err(Error::Timeout) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }
    fn send(&mut self, mut msg: Value) -> Result<()> {
        self.seq += 1;
        msg["schema"] = json!("iphoneMirror.touch.v2");
        msg["generation"] = json!(self.generation);
        msg["seq"] = json!(self.seq);
        if msg["kind"] == "touch_batch" || msg["kind"] == "keyboard_batch" {
            msg["timestampNs"] = json!(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64
            );
        }
        self.pipe.send(&msg, true)
    }
    fn tap_key(&mut self, usage: u8, modifier: Option<u8>) -> Result<()> {
        if !self.keyboard {
            return Err(Error::Unsupported("USB keyboard"));
        }
        // Each iUsbBridge report replaces the full keyboard state. iOS needs
        // to observe Shift / Command before the key itself.
        let mut usages = vec![usage];
        if let Some(m) = modifier {
            self.send(json!({"kind":"keyboard_batch","usages":[m],"releaseAll":false}))?;
            thread::sleep(Duration::from_millis(20));
            usages.push(m);
        }
        let down = self.send(json!({"kind":"keyboard_batch","usages":usages,"releaseAll":false}));
        if down.is_ok() {
            thread::sleep(Duration::from_millis(20));
        }
        down.and(self.send(json!({"kind":"keyboard_batch","usages":[],"releaseAll":true})))
    }
    fn input(&mut self, text: &str) -> Result<()> {
        if !self.paste {
            return Err(Error::Unsupported("USB paste"));
        }
        if text.is_empty() || text.len() > 65536 {
            return Err(Error::Invalid("paste length"));
        }
        let id = format!("{:016x}{:016x}", self.generation, self.seq + 1);
        self.send(json!({"kind":"paste_text","requestId":id,"text":text}))?;
        let deadline = Instant::now() + Duration::from_secs(35);
        loop {
            let v = self
                .pipe
                .recv(deadline.saturating_duration_since(Instant::now()))?
                .header;
            self.event(&v)?;
            if v["event"] == "clipboard_result"
                && v["requestId"] == id
                && v["generation"] == self.generation
            {
                return if v["success"] == true {
                    Ok(())
                } else {
                    Err(Error::NotReady("paste rejected"))
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "000081100011223344556677";
    #[test]
    fn normalize_devices() {
        let rows = devices(
            &json!({"devices":[{"id":"00008110-0011223344556677","paired":true},{"id":ID}]}),
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, State::Locked);
        assert_eq!(rows[0].serial, ID);
        assert!(devices(&json!({"busy":true,"devices":[]})).is_err());
    }
    #[test]
    fn verify_bridge() {
        let mut event = json!({"udid":ID,"transport":"usb","protocol":2,"generation":4,"gateOpen":true,"capabilities":
    ["iphoneMirror.usb_touch.v2","iphoneMirror.usb_keyboard.v1","iphoneMirror.clipboard.rpc.v1"]});
        assert_eq!(ready(&event, ID).unwrap(), (4, true, true));
        assert!(ready(&event, "000081100011223344556678").is_err());
        event["authMode"] = json!("indigo");
        assert_eq!(ready(&event, ID).unwrap(), (4, true, false));
        event["gateOpen"] = json!(false);
        assert!(ready(&event, ID).is_err());
    }
    #[test]
    fn geometry() {
        let g = Geometry {
            w: 100,
            h: 200,
            rotation: 1,
        };
        assert_eq!(g.map(Point { x: 25, y: 100 }).unwrap(), (0.5, 0.75));
        assert!(g.matches_preview(Geometry { w: 50, h: 100, ..g }));
        assert!(!g.matches_preview(Geometry { w: 100, h: 50, ..g }));
        assert!(!g.matches_preview(Geometry { rotation: 2, ..g }));
        assert!(g.map(Point { x: 100, y: 100 }).is_err());
        assert!(
            decode(Packet {
                header: json!({"bytes":4,"width":2,"height":2}),
                body: vec![0; 4]
            })
            .is_err()
        );
    }
    #[test]
    fn snapshots() {
        let mut msg = json!({"event":"nodes","id":1,"appId":"sample","partial":true,"stale":false,
   "nodes":[{"label":"example","frame":[1,2,3,4],"role":"cell","custom":5}]});
        let snapshot = parse_snapshot(msg.clone(), "sample").unwrap();
        assert!(snapshot.partial);
        assert_eq!(snapshot.nodes[0].attributes["custom"], "5");
        assert!(parse_snapshot(msg.clone(), "other").is_err());
        msg["stale"] = json!(true);
        assert!(parse_snapshot(msg, "sample").is_err());
    }
}
