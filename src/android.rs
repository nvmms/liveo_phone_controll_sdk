//! ADB and optional external scrcpy 3.3.3.
use crate::{
    process::{self, Process},
    *,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

pub struct AndroidAdapter {
    adb: PathBuf,
    server: Option<PathBuf>,
    dedup: bool,
}
impl AndroidAdapter {
    pub fn new(adb: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            adb: process::file(&adb.into())?,
            server: None,
            dedup: false,
        })
    }
    /// Opt in to reading the boot ID of online devices with multiple ADB paths.
    pub fn with_boot_id_dedup(mut self) -> Self {
        self.dedup = true;
        self
    }
    pub fn with_scrcpy(mut self, path: impl Into<PathBuf>) -> Result<Self> {
        self.server = Some(process::file(&path.into())?);
        Ok(self)
    }
}
fn listing(data: &[u8]) -> Result<Vec<Endpoint>> {
    let s = std::str::from_utf8(data).map_err(|_| Error::Protocol("adb encoding"))?;
    let mut lines = s
        .lines()
        .skip_while(|s| !s.starts_with("List of devices attached"));
    lines.next().ok_or(Error::Protocol("adb listing"))?;
    let mut out = vec![];
    for line in lines.filter(|s| !s.trim().is_empty()) {
        let mut f = line.split_whitespace();
        let serial = f.next().unwrap().to_owned();
        let state = match f.next() {
            Some("device") => State::Ready,
            Some("offline") => State::Offline,
            Some("unauthorized" | "authorizing") => State::Unauthorized,
            Some(_) => State::Unavailable,
            None => return Err(Error::Protocol("adb row")),
        };
        let name = f
            .clone()
            .find_map(|s| s.strip_prefix("model:"))
            .unwrap_or(&serial)
            .replace('_', " ");
        let transport = f
            .find_map(|s| s.strip_prefix("transport_id:"))
            .map(String::from);
        out.push(Endpoint {
            serial,
            name,
            state,
            transport,
        });
    }
    Ok(out)
}
fn deduplicate(
    mut endpoints: Vec<Endpoint>,
    mut identify: impl FnMut(&Endpoint) -> Option<String>,
) -> Vec<Endpoint> {
    if endpoints.iter().filter(|e| e.state == State::Ready).count() < 2 {
        return endpoints;
    }
    let mut seen = std::collections::BTreeSet::new();
    endpoints.retain(|e| {
        if e.state != State::Ready {
            return true;
        }
        let Some(id) = identify(e) else {
            return true;
        };
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
        {
            return true;
        }
        seen.insert(id.to_ascii_lowercase())
    });
    endpoints
}

impl Adapter for AndroidAdapter {
    fn name(&self) -> &str {
        "android"
    }
    fn discover(&self) -> Result<Vec<Endpoint>> {
        let rows = listing(&process::run(
            process::command(&self.adb).args(["devices", "-l"]),
            Duration::from_secs(8),
        )?)?;
        if !self.dedup {
            return Ok(rows);
        }
        Ok(deduplicate(rows, |e| {
            let adb = Adb {
                path: self.adb.clone(),
                serial: e.serial.clone(),
                transport: e.transport.clone(),
            };
            let bytes = process::run(
                adb.cmd()
                    .args(["shell", "cat", "/proc/sys/kernel/random/boot_id"]),
                Duration::from_secs(2),
            )
            .ok()?;
            Some(String::from_utf8(bytes).ok()?.trim().to_owned())
        }))
    }
    fn connect(&self, e: &Endpoint) -> Result<Box<dyn Device>> {
        let adb = Adb {
            path: self.adb.clone(),
            serial: e.serial.clone(),
            transport: e.transport.clone(),
        };
        if adb.text(&["get-state"])? != "device" || adb.text(&["get-serialno"])? != e.serial {
            return Err(Error::Disconnected);
        }
        Ok(Box::new(Phone {
            adb,
            server: self.server.clone(),
            stream: None,
            control: false,
            held: None,
        }))
    }
}
#[derive(Clone)]
struct Adb {
    path: PathBuf,
    serial: String,
    transport: Option<String>,
}
impl Adb {
    fn cmd(&self) -> std::process::Command {
        let mut c = process::command(&self.path);
        match &self.transport {
            Some(id) => c.args(["-t", id]),
            None => c.args(["-s", &self.serial]),
        };
        c
    }
    fn get(&self, args: &[&str]) -> Result<Vec<u8>> {
        process::run(self.cmd().args(args), Duration::from_secs(12))
    }
    fn text(&self, args: &[&str]) -> Result<String> {
        Ok(std::str::from_utf8(&self.get(args)?)
            .map_err(|_| Error::Protocol("adb response"))?
            .trim()
            .to_owned())
    }
}
fn focused_package(dump: &str) -> Option<String> {
    dump.lines()
        .find_map(|l| l.trim().strip_prefix("mCurrentFocus="))
        .and_then(|v| v.split_whitespace().find_map(|s| s.split_once('/')))
        .map(|(p, _)| p.to_owned())
}

struct FocusShell {
    process: Process,
    replies: mpsc::Receiver<Option<String>>,
}
impl FocusShell {
    fn open(adb: &Adb) -> Result<Self> {
        // Reuse one shell on the selected transport. Only a fixed trigger is
        // written to stdin; an empty response still ends with a delimiter.
        let mut process = Process(adb.cmd().args([
            "shell",
            "while read tick; do dumpsys -t 2 window | grep mCurrentFocus; echo LYVO_END; done",
        ]).stdin(Stdio::piped()).spawn()?);
        let mut output = BufReader::new(process.0.stdout.take().unwrap());
        let (tx, replies) = mpsc::sync_channel(1);
        thread::Builder::new().name("adb-focus-output".into()).spawn(move || {
            let mut line = String::new();
            let mut app = None;
            loop {
                line.clear();
                if !matches!(output.by_ref().take(8192).read_line(&mut line), Ok(n) if n > 0 && line.ends_with('\n')) {
                    break;
                }
                if line.trim() == "LYVO_END" {
                    if tx.send(app.take()).is_err() { break; }
                } else if app.is_none() {
                    app = focused_package(&line);
                }
            }
        })?;
        Ok(Self { process, replies })
    }
    fn query(&mut self, stop: &AtomicBool) -> Result<Option<String>> {
        self.process.0.stdin.as_mut().unwrap().write_all(b"1\n")?;
        process::receive_until(stop, Instant::now() + Duration::from_secs(3), |timeout| {
            self.replies.recv_timeout(timeout).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => Error::Timeout,
                _ => Error::Disconnected,
            })
        })
    }
}
struct AndroidForeground {
    adb: Adb,
    shell: Option<FocusShell>,
}
impl ForegroundReader for AndroidForeground {
    fn sample(&mut self, stop: &AtomicBool) -> Result<Option<String>> {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Disconnected);
        }
        if self.shell.is_none() {
            self.shell = Some(FocusShell::open(&self.adb)?);
        }
        let result = self.shell.as_mut().unwrap().query(stop);
        if result.is_err() {
            self.shell = None;
        }
        result
    }
}

struct Phone {
    adb: Adb,
    server: Option<PathBuf>,
    stream: Option<Stream>,
    control: bool,
    held: Option<Point>,
}
impl Phone {
    fn enabled(&self) -> Result<()> {
        if self.control {
            Ok(())
        } else {
            Err(Error::NotReady("control disabled"))
        }
    }
    fn stream(&mut self) -> Result<&mut Stream> {
        self.enabled()?;
        self.stream
            .as_mut()
            .ok_or(Error::NotReady("start mirror first"))
    }
    fn write_text(&mut self, text: &str, paste: bool) -> Result<()> {
        if text.len() > (1 << 18) - 14 || (text.is_empty() && paste) {
            return Err(Error::Invalid("clipboard size"));
        }
        let mut packet = vec![9, 0, 0, 0, 0, 0, 0, 0, 0, paste as u8];
        packet.extend((text.len() as u32).to_be_bytes());
        packet.extend(text.as_bytes());
        self.stream()?.send(&packet)
    }
}
impl Device for Phone {
    fn capabilities(&self) -> Capabilities {
        let online = self.control && self.stream.is_some();
        Capabilities {
            control: true,
            mirror: self.server.is_some(),
            screenshot: true,
            touch: self.control,
            keys: self.control,
            input_text: online,
            clipboard_read: online,
            clipboard_write: online,
            foreground: true,
            nodes: true,
        }
    }
    fn start_mirror(&mut self) -> Result<()> {
        if self.stream.is_none() {
            self.stream = Some(Stream::open(
                &self.adb,
                self.server
                    .as_ref()
                    .ok_or(Error::Unsupported("scrcpy not configured"))?,
            )?);
        }
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<Frame>> {
        let s = self.stream.as_ref().ok_or(Error::NotReady("mirror"))?;
        match s.frames.recv_timeout(Duration::from_millis(16)) {
            Ok(Ok(frame)) => Ok(Some(frame)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            failed => {
                self.stop_mirror()?;
                Err(failed
                    .ok()
                    .and_then(Result::err)
                    .unwrap_or(Error::Disconnected))
            }
        }
    }
    fn stop_mirror(&mut self) -> Result<()> {
        self.held = None;
        self.stream = None;
        Ok(())
    }
    fn set_control(&mut self, enabled: bool) -> Result<()> {
        if !enabled && let Some(p) = self.held {
            let _ = self.touch(Touch::Up, p);
        }
        self.control = enabled;
        Ok(())
    }
    fn screenshot(&mut self) -> Result<Frame> {
        let bytes = self.adb.get(&["exec-out", "screencap", "-p"])?;
        if bytes.len() < 33
            || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
            || !bytes.ends_with(b"IEND\xaeB\x60\x82")
        {
            return Err(Error::Protocol("PNG"));
        }
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        Ok(Frame {
            width,
            height,
            format: Format::Png,
            bytes,
        })
    }
    fn foreground_app(&mut self) -> Result<Option<String>> {
        let dump = self
            .adb
            .text(&["shell", "dumpsys -t 2 window | grep mCurrentFocus"])?;
        Ok(focused_package(&dump))
    }
    fn foreground_reader(&self) -> Result<Box<dyn ForegroundReader>> {
        Ok(Box::new(AndroidForeground {
            adb: self.adb.clone(),
            shell: None,
        }))
    }
    fn nodes(&mut self) -> Result<Snapshot> {
        parse_nodes(
            self.adb
                .get(&["exec-out", "uiautomator", "dump", "/dev/tty"])?,
        )
    }
    fn tap(&mut self, p: Point) -> Result<()> {
        self.enabled()?;
        if self.stream.is_some() {
            self.touch(Touch::Down, p)?;
            thread::sleep(Duration::from_millis(40));
            return self.touch(Touch::Up, p);
        }
        self.adb
            .get(&["shell", "input", "tap", &p.x.to_string(), &p.y.to_string()])?;
        Ok(())
    }
    fn swipe(&mut self, p: Point, q: Point, d: Duration) -> Result<()> {
        self.enabled()?;
        check_duration(d)?;
        process::run(
            self.adb.cmd().args([
                "shell",
                "input",
                "swipe",
                &p.x.to_string(),
                &p.y.to_string(),
                &q.x.to_string(),
                &q.y.to_string(),
                &d.as_millis().to_string(),
            ]),
            d + Duration::from_secs(5),
        )?;
        Ok(())
    }
    fn touch(&mut self, phase: Touch, p: Point) -> Result<()> {
        if (phase == Touch::Down) != self.held.is_none() {
            return Err(Error::Invalid("touch sequence"));
        }
        let s = self.stream()?;
        s.send(&touch_packet(phase, p, s.size)?)?;
        self.held = (phase != Touch::Up).then_some(p);
        Ok(())
    }
    fn press_key(&mut self, key: Key) -> Result<()> {
        self.enabled()?;
        let code = match key {
            Key::Enter => 66,
            Key::Backspace => 67,
            Key::Tab => 61,
            Key::Space => 62,
            Key::Left => 21,
            Key::Right => 22,
            Key::Up => 19,
            Key::Down => 20,
            Key::Home => 3,
            Key::Back => 4,
            Key::Recent => 187,
        };
        self.adb
            .get(&["shell", "input", "keyevent", &code.to_string()])?;
        Ok(())
    }
    fn type_key(&mut self, key: Keystroke) -> Result<()> {
        // scrcpy 3.3.3 INJECT_KEYCODE: type, action, code, repeat, meta (big-endian).
        // Keep down/up together on the existing socket, without spawning adb.
        let meta: u32 = if key.ctrl {
            0x3000
        } else if key.shift {
            0x41
        } else {
            0
        };
        let mut packet = [0; 28];
        for (action, event) in packet.as_chunks_mut::<14>().0.iter_mut().enumerate() {
            event[1] = action as u8;
            event[2..6].copy_from_slice(&u32::from(key.android).to_be_bytes());
            event[10..14].copy_from_slice(&meta.to_be_bytes());
        }
        self.stream()?.send(&packet)
    }
    fn input_text(&mut self, text: &str) -> Result<()> {
        self.write_text(text, true)
    }
    fn set_clipboard(&mut self, text: &str) -> Result<()> {
        self.write_text(text, false)
    }
    fn clipboard(&mut self) -> Result<String> {
        let s = self.stream()?;
        s.send(&[8, 0])?;
        let result = (|| {
            let mut header = [0; 5];
            s.ctrl.read_exact(&mut header)?;
            let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
            if header[0] != 0 || len > (1 << 18) - 5 {
                return Err(Error::Protocol("clipboard reply"));
            }
            let mut buf = vec![0; len];
            s.ctrl.read_exact(&mut buf)?;
            String::from_utf8(buf).map_err(|_| Error::Protocol("clipboard encoding"))
        })();
        if result.is_err() {
            self.stop_mirror()?;
        }
        result
    }
}
fn touch_packet(phase: Touch, p: Point, (w, h): (u32, u32)) -> Result<[u8; 32]> {
    if p.x >= w || p.y >= h || w > 65535 || h > 65535 {
        return Err(Error::Invalid("touch position"));
    }
    let mut b = [0; 32];
    b[0] = 2;
    b[1] = match phase {
        Touch::Down => 0,
        Touch::Up => 1,
        Touch::Move => 2,
    };
    b[10..14].copy_from_slice(&p.x.to_be_bytes());
    b[14..18].copy_from_slice(&p.y.to_be_bytes());
    b[18..20].copy_from_slice(&(w as u16).to_be_bytes());
    b[20..22].copy_from_slice(&(h as u16).to_be_bytes());
    if phase != Touch::Up {
        b[22..24].fill(255);
    }
    Ok(b)
}

fn parse_nodes(mut raw: Vec<u8>) -> Result<Snapshot> {
    use quick_xml::{Reader, XmlVersion, events::Event};
    let err = Error::Protocol("UI hierarchy");
    let s = std::str::from_utf8(&raw).map_err(|_| err.clone())?;
    let end = s.rfind("</hierarchy>").ok_or(err.clone())? + 12;
    let mut reader = Reader::from_str(&s[..end]);
    let mut nodes = vec![];
    let mut parents = Vec::new();
    loop {
        let event = reader.read_event().map_err(|_| err.clone())?;
        match &event {
            Event::Empty(e) | Event::Start(e) if e.name().as_ref() == "node" => {
                if nodes.len() >= 50000 || parents.len() > 512 {
                    return Err(err);
                }
                let mut attrs = BTreeMap::new();
                for a in e.attributes() {
                    let a = a.map_err(|_| err.clone())?;
                    attrs.insert(
                        a.key.as_ref().to_owned(),
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .map_err(|_| err.clone())?
                            .into_owned(),
                    );
                }
                let bounds = attrs.get("bounds").and_then(|s| {
                    let [x, y, r, b]: [f64; 4] = s
                        .split(['[', ']', ','])
                        .filter(|v| !v.is_empty())
                        .map(str::parse)
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .ok()?
                        .try_into()
                        .ok()?;
                    Some([x, y, r - x, b - y])
                });
                nodes.push(Node {
                    parent: parents.last().copied(),
                    role: attrs.get("class").cloned().unwrap_or_default(),
                    label: attrs
                        .get("text")
                        .filter(|s| !s.is_empty())
                        .or_else(|| attrs.get("content-desc"))
                        .cloned()
                        .unwrap_or_default(),
                    bounds,
                    attributes: attrs,
                });
                if matches!(event, Event::Start(_)) {
                    parents.push(nodes.len() - 1);
                }
            }
            Event::End(e) if e.name().as_ref() == "node" => {
                parents.pop().ok_or(err.clone())?;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    raw.truncate(end);
    Ok(Snapshot {
        nodes,
        partial: false,
        raw,
    })
}

// Remove only the temporary port allocated for this handshake, even on early return.
struct Forward<'a>(&'a Adb, u16);
impl Drop for Forward<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .get(&["forward", "--remove", &format!("tcp:{}", self.1)]);
    }
}
struct Stream {
    _process: Process,
    video: TcpStream,
    ctrl: TcpStream,
    size: (u32, u32),
    frames: mpsc::Receiver<Result<Frame>>,
}
impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.video.shutdown(Shutdown::Both);
        let _ = self.ctrl.shutdown(Shutdown::Both);
    }
}
impl Stream {
    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        if let Err(e) = self.ctrl.write_all(bytes) {
            let _ = self.ctrl.shutdown(Shutdown::Both);
            return Err(e.into());
        }
        Ok(())
    }
    fn open(adb: &Adb, server: &std::path::Path) -> Result<Self> {
        const REMOTE: &str = "/data/local/tmp/liveo-scrcpy-3.3.3.jar";
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = format!(
            "{:08x}",
            (std::process::id().wrapping_mul(65537) ^ NEXT.fetch_add(1, Ordering::Relaxed))
                & 0x7fffffff
        );
        process::run(
            adb.cmd().arg("push").arg(server).arg(REMOTE),
            Duration::from_secs(15),
        )?;
        let port = adb
            .text(&["forward", "tcp:0", &format!("localabstract:scrcpy_{id}")])?
            .parse::<u16>()
            .map_err(|_| Error::Protocol("adb forward"))?;
        let forward = Forward(adb, port);
        let mut child=Process(adb.cmd().args(["shell",&format!("CLASSPATH={REMOTE} app_process / com.genymobile.scrcpy.Server 3.3.3 scid={id} tunnel_forward=true audio=false max_fps=30 video_bit_rate=4000000 send_device_meta=false cleanup=false clipboard_autosync=false")]).stdout(Stdio::null()).spawn()?);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let start = Instant::now();
        let mut video = loop {
            if child.0.try_wait()?.is_some() {
                return Err(Error::NotReady("scrcpy server 3.3.3"));
            }
            if start.elapsed() > Duration::from_secs(8) {
                return Err(Error::Timeout);
            }
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
                s.set_read_timeout(Some(Duration::from_millis(800)))?;
                let mut dummy = [0];
                if s.read_exact(&mut dummy).is_ok() && dummy == [0] {
                    break s;
                }
            }
            thread::sleep(Duration::from_millis(60));
        };
        let ctrl = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        ctrl.set_nodelay(true)?;
        ctrl.set_read_timeout(Some(Duration::from_secs(2)))?;
        ctrl.set_write_timeout(Some(Duration::from_secs(2)))?;
        video.set_read_timeout(Some(Duration::from_secs(8)))?;
        let mut header = [0; 12];
        video.read_exact(&mut header)?;
        let w = u32::from_be_bytes(header[4..8].try_into().unwrap());
        let h = u32::from_be_bytes(header[8..].try_into().unwrap());
        if &header[..4] != b"h264" || w == 0 || h == 0 || w > 65535 || h > 65535 {
            return Err(Error::Protocol("scrcpy metadata"));
        }
        drop(forward);
        video.set_read_timeout(None)?;
        let mut reader = video.try_clone()?;
        let (tx, frames) = mpsc::sync_channel(3);
        thread::spawn(move || {
            loop {
                let result = video_frame(&mut reader, w, h);
                let failed = result.is_err();
                if tx.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Ok(Self {
            _process: child,
            video,
            ctrl,
            size: (w, h),
            frames,
        })
    }
}
fn video_frame(r: &mut impl Read, width: u32, height: u32) -> Result<Frame> {
    let mut header = [0; 12];
    r.read_exact(&mut header)?;
    let pts = u64::from_be_bytes(header[..8].try_into().unwrap());
    let n = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
    if n == 0 || n > 16 * 1024 * 1024 {
        return Err(Error::Protocol("scrcpy packet size"));
    }
    let mut bytes = vec![0; n];
    r.read_exact(&mut bytes)?;
    Ok(Frame {
        width,
        height,
        format: Format::H264 {
            config: pts >> 63 == 1,
            key: pts & (1 << 62) != 0,
            pts_us: pts & ((1 << 62) - 1),
        },
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases() {
        let mut rows =
            listing(b"List of devices attached\nA device\nB device\nC unauthorized\nD device\n")
                .unwrap();
        let bad = deduplicate(rows.clone(), |_| Some("unknown".into()));
        assert_eq!(bad.len(), 4);
        rows = deduplicate(rows, |e| {
            (e.serial != "D").then(|| "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".into())
        });
        assert_eq!(
            rows.iter().map(|e| e.serial.as_str()).collect::<Vec<_>>(),
            ["A", "C", "D"]
        );
    }
    #[test]
    fn states() {
        let d=listing(b"List of devices attached\nA device model:Phone_Test transport_id:4\nB unauthorized\nC offline\n").unwrap();
        assert_eq!(d[0].name, "Phone Test");
        assert_eq!(d[0].transport.as_deref(), Some("4"));
        assert_eq!(d[1].state, State::Unauthorized);
        assert_eq!(d[2].state, State::Offline);
        assert!(listing(b"daemon failed").is_err());
    }
    #[test]
    fn hierarchy() {
        let s=parse_nodes(br#"<hierarchy><node class="A"><node text="a&amp;b" bounds="[1,2][4,6]"/></node></hierarchy>UI dumped"#.to_vec()).unwrap();
        assert_eq!(s.nodes[1].parent, Some(0));
        assert_eq!(s.nodes[1].label, "a&b");
        assert_eq!(s.nodes[1].bounds, Some([1., 2., 3., 4.]));
        assert!(s.raw.ends_with(b"</hierarchy>"));
        assert!(parse_nodes(b"<hierarchy><node>".to_vec()).is_err());
    }
    #[test]
    fn video() {
        let mut data = &b"\x40\0\0\0\0\0\0\x05\0\0\0\x01z"[..];
        let f = video_frame(&mut data, 30, 60).unwrap();
        assert_eq!(
            f.format,
            Format::H264 {
                config: false,
                key: true,
                pts_us: 5
            }
        );
        assert!(video_frame(&mut &[255u8; 12][..], 1, 2).is_err());
    }
    #[test]
    fn touch() {
        let p = Point { x: 254, y: 600 };
        assert!(touch_packet(Touch::Down, p, (254, 700)).is_err());
        let b = touch_packet(Touch::Down, p, (320, 700)).unwrap();
        assert_eq!(
            &b[10..24],
            &[0, 0, 0, 254, 0, 0, 2, 88, 1, 64, 2, 188, 255, 255]
        );
    }
}
