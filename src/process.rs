use crate::{Error, Result};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) fn file(path: &Path) -> Result<PathBuf> {
    if !path.is_file() {
        return Err(Error::Invalid("runtime file path"));
    }
    Ok(path.canonicalize()?)
}

pub(crate) fn command(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    cmd
}

pub(crate) fn receive_until<T>(
    stop: &std::sync::atomic::AtomicBool,
    deadline: Instant,
    mut receive: impl FnMut(Duration) -> Result<T>,
) -> Result<T> {
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Timeout);
        }
        match receive(remaining.min(Duration::from_millis(50))) {
            Err(Error::Timeout) => continue,
            result => return result,
        }
    }
    Err(Error::Disconnected)
}

pub(crate) struct Process(pub Child);
impl Process {
    pub fn wait(&mut self, timeout: Duration) -> Result<bool> {
        let begin = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status.success());
            }
            if begin.elapsed() >= timeout {
                return Err(Error::Timeout);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(feature = "android")]
pub(crate) fn run(cmd: &mut Command, timeout: Duration) -> Result<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut child = Process(cmd.spawn()?);
    let stdout = child
        .0
        .stdout
        .take()
        .ok_or(Error::Protocol("missing stdout"))?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let start = Instant::now();
    thread::spawn(move || {
        let mut bytes = vec![];
        let result = stdout
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = tx.send(result);
    });
    let bytes = rx.recv_timeout(timeout).map_err(|_| Error::Timeout)??;
    if bytes.len() as u64 > LIMIT {
        return Err(Error::Protocol("oversized process output"));
    }
    if !child.wait(timeout.saturating_sub(start.elapsed()))? {
        return Err(Error::NotReady("external command failed"));
    }
    Ok(bytes)
}

#[cfg(feature = "ios")]
pub(crate) mod json {
    use super::*;
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader, Write},
        sync::mpsc,
    };

    pub struct Packet {
        pub header: Value,
        pub body: Vec<u8>,
    }
    pub struct Pipe {
        child: Process,
        send: Option<mpsc::SyncSender<Vec<u8>>>,
        receive: mpsc::Receiver<Result<Packet>>,
        writes: mpsc::Receiver<std::io::Result<()>>,
    }
    fn read(r: &mut impl BufRead, video: bool) -> Result<Packet> {
        let mut line = Vec::new();
        r.take(2 * 1024 * 1024).read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Err(Error::Disconnected);
        }
        if line.last() != Some(&b'\n') {
            return Err(Error::Protocol("invalid JSON line"));
        }
        let header: Value =
            serde_json::from_slice(&line).map_err(|_| Error::Protocol("invalid JSON"))?;
        let size = if video {
            header["bytes"].as_u64().unwrap_or(0)
        } else {
            0
        };
        if size > 64 * 1024 * 1024 {
            return Err(Error::Protocol("oversized frame"));
        }
        let mut body = vec![0; size as usize];
        r.read_exact(&mut body)?;
        Ok(Packet { header, body })
    }
    impl Pipe {
        pub fn open(cmd: &mut Command, video: bool) -> Result<Self> {
            let mut child = Process(cmd.stdin(Stdio::piped()).spawn()?);
            let mut r = BufReader::new(child.0.stdout.take().unwrap());
            let mut w = child.0.stdin.take().unwrap();
            let (out, receive) = mpsc::sync_channel(8);
            let (send, input) = mpsc::sync_channel::<Vec<u8>>(1);
            let (done, writes) = mpsc::channel();
            thread::spawn(move || {
                loop {
                    let packet = read(&mut r, video);
                    let failed = packet.is_err();
                    if out.send(packet).is_err() || failed {
                        break;
                    }
                }
            });
            thread::spawn(move || {
                for bytes in input {
                    let written = w.write_all(&bytes).and_then(|_| w.flush());
                    let failed = written.is_err();
                    if done.send(written).is_err() || failed {
                        break;
                    }
                }
            });
            Ok(Self {
                child,
                send: Some(send),
                receive,
                writes,
            })
        }
        pub fn send(&mut self, msg: &Value, binary: bool) -> Result<()> {
            let mut buf = Vec::new();
            if binary {
                buf.extend([0; 4]);
            }
            serde_json::to_writer(&mut buf, msg).map_err(|_| Error::Invalid("JSON payload"))?;
            if binary {
                let n = (buf.len() - 4) as u32;
                buf[..4].copy_from_slice(&n.to_le_bytes());
            } else {
                buf.push(b'\n');
            }
            self.send
                .as_ref()
                .ok_or(Error::Disconnected)?
                .try_send(buf)
                .map_err(|_| Error::Disconnected)?;
            self.writes
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| Error::Timeout)??;
            Ok(())
        }
        pub fn recv(&self, timeout: Duration) -> Result<Packet> {
            self.receive.recv_timeout(timeout).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => Error::Timeout,
                _ => Error::Disconnected,
            })?
        }
        pub fn request(&mut self, msg: Value, seconds: u64) -> Result<Packet> {
            self.request_with_detail(msg, seconds, &mut None)
        }
        pub fn request_with_detail(
            &mut self,
            msg: Value,
            seconds: u64,
            detail: &mut Option<String>,
        ) -> Result<Packet> {
            *detail = None;
            self.send(&msg, false)?;
            let p = self.recv(Duration::from_secs(seconds))?;
            if p.header["ok"] != true {
                *detail = p.header["error"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().filter(|c| !c.is_control()).take(300).collect());
                return Err(Error::NotReady("mirror host request"));
            }
            Ok(p)
        }
        pub fn close(&mut self) {
            self.send.take();
            let _ = self.child.wait(Duration::from_secs(8));
        }
    }
    impl Drop for Pipe {
        fn drop(&mut self) {
            if self.send.is_some() {
                self.close();
            }
        }
    }
}
