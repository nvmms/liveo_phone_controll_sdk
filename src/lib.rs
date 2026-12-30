#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

#[cfg(feature = "android")]
pub mod android;
mod discovery;
mod keyboard;
pub use keyboard::Keystroke;
#[cfg(feature = "ios")]
pub mod ios;
#[cfg(any(feature = "android", feature = "ios"))]
mod process;
pub use discovery::*;

use std::{collections::BTreeMap, fmt, time::Duration};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Invalid(&'static str),
    Unsupported(&'static str),
    NotReady(&'static str),
    Protocol(&'static str),
    Timeout,
    Disconnected,
    Io(std::io::ErrorKind),
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        match e.kind() {
            TimedOut | WouldBlock => Self::Timeout,
            BrokenPipe | UnexpectedEof | ConnectionReset | ConnectionAborted => Self::Disconnected,
            kind => Self::Io(kind),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(s) => write!(f, "invalid {s}"),
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::NotReady(s) => write!(f, "not ready: {s}"),
            Self::Protocol(s) => write!(f, "protocol error: {s}"),
            Self::Timeout => f.write_str("operation timed out"),
            Self::Disconnected => f.write_str("device disconnected"),
            Self::Io(k) => write!(f, "I/O error: {k}"),
        }
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub mirror: bool,
    /// The adapter has a configured control backend. Input flags reflect current readiness.
    pub control: bool,
    pub screenshot: bool,
    pub touch: bool,
    pub keys: bool,
    pub input_text: bool,
    pub clipboard_read: bool,
    pub clipboard_write: bool,
    pub foreground: bool,
    pub nodes: bool,
}

/// Display pixels, origin at the upper left. Use the current full-resolution frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: u32,
    pub y: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Backspace,
    Tab,
    Space,
    Left,
    Right,
    Up,
    Down,
    Home,
    Back,
    Recent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Down,
    Move,
    Up,
}

/// Buffer is owned by the caller. BGRA is packed, top row first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Bgra,
    H264 {
        config: bool,
        key: bool,
        pts_us: u64,
    },
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub bytes: Vec<u8>,
}

/// A display copy. Use the native dimensions for input and node coordinates.
pub struct PreviewFrame {
    pub frame: Frame,
    pub native_width: u32,
    pub native_height: u32,
}

impl From<Frame> for PreviewFrame {
    fn from(frame: Frame) -> Self {
        Self {
            native_width: frame.width,
            native_height: frame.height,
            frame,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub parent: Option<usize>,
    pub role: String,
    pub label: String,
    /// Left, top, width, height in display pixels, when available.
    pub bounds: Option<[f64; 4]>,
    pub attributes: BTreeMap<String, String>,
}

pub struct Snapshot {
    pub nodes: Vec<Node>,
    pub partial: bool,
    /// Original data returned by the external provider, XML or JSON.
    pub raw: Vec<u8>,
}

/// Read only foreground identifiers on a dedicated worker. Reuse one reader
/// per session, make one request at a time, and signal cancellation on stop.
pub trait ForegroundReader: Send {
    fn sample(&mut self, stop: &std::sync::atomic::AtomicBool) -> Result<Option<String>>;
}

/// One device session. The host chooses which operations to run.
/// Built-in sessions also clean up on drop. An input timeout must not be retried blindly.
pub trait Device: Send {
    fn capabilities(&self) -> Capabilities;
    fn start_mirror(&mut self) -> Result<()> {
        Err(Error::Unsupported("mirror"))
    }
    /// Optional detail from the last failed mirror open or frame request.
    /// Treat as untrusted, local display text. Never use it to decide on an install.
    fn mirror_error(&self) -> Option<&str> {
        None
    }
    /// Pull one frame/packet. None means no new frame is ready.
    fn next_frame(&mut self) -> Result<Option<Frame>> {
        Err(Error::Unsupported("mirror"))
    }
    /// Request a smaller preview when supported by the host. The limit is a
    /// hint; initial frames and frames after rotation may be full resolution.
    fn next_preview(&mut self, _max_edge: u32) -> Result<Option<PreviewFrame>> {
        self.next_frame().map(|frame| frame.map(Into::into))
    }
    fn stop_mirror(&mut self) -> Result<()> {
        Ok(())
    }
    fn set_control(&mut self, _enabled: bool) -> Result<()> {
        Err(Error::Unsupported("control"))
    }
    /// Start enabling input or advance an existing handshake. While pending
    /// (false), keep reading frames and poll again. set_control(false) cancels.
    fn poll_enable_control(&mut self) -> Result<bool> {
        self.set_control(true)?;
        Ok(true)
    }
    fn screenshot(&mut self) -> Result<Frame> {
        Err(Error::Unsupported("screenshot"))
    }
    fn foreground_app(&mut self) -> Result<Option<String>> {
        Err(Error::Unsupported("foreground"))
    }
    /// Creates a lazy reader without performing device I/O on the video thread.
    fn foreground_reader(&self) -> Result<Box<dyn ForegroundReader>> {
        Err(Error::Unsupported("foreground reader"))
    }
    fn nodes(&mut self) -> Result<Snapshot> {
        Err(Error::Unsupported("nodes"))
    }
    fn touch(&mut self, _phase: Touch, _point: Point) -> Result<()> {
        Err(Error::Unsupported("touch"))
    }
    fn tap(&mut self, at: Point) -> Result<()> {
        self.touch(Touch::Down, at)?;
        std::thread::sleep(Duration::from_millis(40));
        self.touch(Touch::Up, at)
    }
    fn long_press(&mut self, at: Point, duration: Duration) -> Result<()> {
        self.swipe(at, at, duration)
    }
    fn swipe(&mut self, from: Point, to: Point, duration: Duration) -> Result<()> {
        check_duration(duration)?;
        self.touch(Touch::Down, from)?;
        let steps = duration.as_millis().div_ceil(16) as u64;
        let start = std::time::Instant::now();
        let mut last = from;
        for i in 1..=steps {
            let lerp = |a, b| ((a as u64 * (steps - i) + b as u64 * i) / steps) as u32;
            let point = Point {
                x: lerp(from.x, to.x),
                y: lerp(from.y, to.y),
            };
            std::thread::sleep(
                (duration * i as u32 / steps as u32).saturating_sub(start.elapsed()),
            );
            if point != last {
                if let Err(e) = self.touch(Touch::Move, point) {
                    let _ = self.touch(Touch::Up, last);
                    return Err(e);
                }
                last = point;
            }
        }
        self.touch(Touch::Up, last)
    }
    fn press_key(&mut self, _key: Key) -> Result<()> {
        Err(Error::Unsupported("keys"))
    }
    /// Tap a desktop keyboard key, including its modifiers. Requires an active mirror.
    fn type_key(&mut self, _key: Keystroke) -> Result<()> {
        Err(Error::Unsupported("keyboard"))
    }
    /// May overwrite the device clipboard. Does not press Enter.
    fn input_text(&mut self, _text: &str) -> Result<()> {
        Err(Error::Unsupported("text"))
    }
    fn clipboard(&mut self) -> Result<String> {
        Err(Error::Unsupported("clipboard read"))
    }
    fn set_clipboard(&mut self, _text: &str) -> Result<()> {
        Err(Error::Unsupported("clipboard write"))
    }
    fn disconnect(mut self: Box<Self>) -> Result<()> {
        self.stop_mirror()
    }
}

fn check_duration(d: Duration) -> Result<()> {
    if !(1..=60000).contains(&d.as_millis()) {
        return Err(Error::Invalid("gesture duration"));
    }
    Ok(())
}
