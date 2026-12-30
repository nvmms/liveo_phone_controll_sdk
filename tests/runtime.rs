#![cfg(all(feature = "android", feature = "ios"))]
use liveo_phone_control_sdk::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    thread,
    time::Duration,
};

#[test]
fn adapters_with_external_protocol_peers() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("liveo-{}-{port}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let helper = dir.join(format!("mock{port}{}", std::env::consts::EXE_SUFFIX));
    let status = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args([
            "-C",
            "debuginfo=0",
            "--edition=2024",
            "tests/fixtures/runtime.rs",
            "-o",
        ])
        .arg(&helper)
        .status()
        .unwrap();
    assert!(status.success());
    let mut sdk = DeviceSdk::new();
    sdk.register(
        android::AndroidAdapter::new(&helper)
            .unwrap()
            .with_scrcpy(&helper)
            .unwrap(),
    )
    .unwrap();
    sdk.register(
        ios::IosAdapter::new(&helper)
            .unwrap()
            .with_reader(&helper)
            .unwrap()
            .with_bridge(&helper)
            .unwrap(),
    )
    .unwrap();
    let report = sdk.discover();
    assert!(report.errors.is_empty());
    assert_eq!(report.devices.len(), 2);
    let mut a = sdk.connect(report.devices.keys().next().unwrap()).unwrap();
    let mut i = sdk.connect(report.devices.keys().last().unwrap()).unwrap();
    assert_eq!(a.foreground_app().unwrap().as_deref(), Some("org.example"));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut reader = a.foreground_reader().unwrap();
    assert_eq!(
        reader.sample(&stop).unwrap().as_deref(),
        Some("org.example")
    );
    assert_eq!(reader.sample(&stop).unwrap(), None);
    assert_eq!(
        reader.sample(&stop).unwrap().as_deref(),
        Some("org.example")
    );
    drop(reader);
    assert_eq!(a.nodes().unwrap().nodes[0].label, "one");
    assert_eq!(a.screenshot().unwrap().format, Format::Png);
    let peer = thread::spawn(move || {
        let (mut video, _) = listener.accept().unwrap();
        video.write_all(b"\0h264\0\0\0\x20\0\0\0\x40").unwrap();
        let (mut control, _) = listener.accept().unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        video.write_all(b"\x40\0\0\0\0\0\0\x01\0\0\0\x01x").unwrap();
        let mut contacts = [0; 64];
        control.read_exact(&mut contacts).unwrap();
        assert_eq!(&contacts[..2], &[2, 0]);
        assert_eq!(&contacts[32..34], &[2, 1]);
        for (code, meta) in [(29u32, 0x41u32), (31, 0x3000), (67, 0)] {
            for action in [0, 1] {
                let mut packet = [0; 14];
                control.read_exact(&mut packet).unwrap();
                assert_eq!(packet[..2], [0, action]);
                assert_eq!(packet[2..6], code.to_be_bytes());
                assert_eq!(packet[6..10], [0; 4]);
                assert_eq!(packet[10..], meta.to_be_bytes());
            }
        }
        let mut text = [0; 20];
        control.read_exact(&mut text).unwrap();
        assert_eq!(&text[14..], "你好".as_bytes());
        assert_eq!(text[9], 1);
        let mut query = [0; 2];
        control.read_exact(&mut query).unwrap();
        assert_eq!(query, [8, 0]);
        control.write_all(b"\0\0\0\0\x03abc").unwrap();
        assert_eq!(control.read(&mut query).unwrap(), 0);
    });
    let p = Point { x: 1, y: 1 };
    assert!(a.tap(p).is_err());
    a.start_mirror().unwrap();
    assert!(a.poll_enable_control().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let frame = loop {
        if let Some(f) = a.next_frame().unwrap() {
            break f;
        }
        assert!(std::time::Instant::now() < deadline);
    };
    assert_eq!(frame.bytes, b"x");
    a.tap(p).unwrap();
    a.type_key(Keystroke::new("A", false, false).unwrap())
        .unwrap();
    a.type_key(Keystroke::new("c", false, true).unwrap())
        .unwrap();
    a.type_key(Keystroke::new("Backspace", false, false).unwrap())
        .unwrap();
    a.input_text("你好").unwrap();
    assert_eq!(a.clipboard().unwrap(), "abc");
    a.disconnect().unwrap();
    peer.join().unwrap();
    assert!(i.set_control(true).is_err());
    assert_eq!(i.screenshot().unwrap().format, Format::Bgra);
    assert!(i.next_frame().is_err());
    i.start_mirror().unwrap();
    assert_eq!(i.next_frame().unwrap().unwrap().bytes.len(), 100 * 200 * 4);
    assert_eq!(i.foreground_app().unwrap().as_deref(), Some("sample"));
    let mut reader = i.foreground_reader().unwrap();
    assert_eq!(reader.sample(&stop).unwrap().as_deref(), Some("sample"));
    assert_eq!(reader.sample(&stop).unwrap(), None);
    assert_eq!(reader.sample(&stop).unwrap().as_deref(), Some("sample2"));
    stop.store(true, std::sync::atomic::Ordering::Release);
    assert!(reader.sample(&stop).is_err());
    drop(reader);
    assert_eq!(i.nodes().unwrap().nodes[0].label, "demo");
    assert!(!i.poll_enable_control().unwrap());
    assert!(!i.capabilities().touch);
    assert!(i.next_preview(1).unwrap().is_some());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !i.poll_enable_control().unwrap() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(i.capabilities().input_text);
    let preview = i.next_preview(1).unwrap().unwrap();
    assert_eq!((preview.native_width, preview.native_height), (100, 200));
    assert_eq!((preview.frame.width, preview.frame.height), (1, 1));
    assert!(i.capabilities().touch);
    let edge = Point { x: 50, y: 199 };
    let middle = Point { x: 50, y: 100 };
    i.touch(Touch::Down, edge).unwrap();
    i.touch(Touch::Move, middle).unwrap();
    i.touch(Touch::Move, middle).unwrap();
    i.touch(Touch::Up, middle).unwrap();
    i.touch(Touch::Down, p).unwrap();
    i.touch(Touch::Move, edge).unwrap();
    i.touch(Touch::Up, edge).unwrap();
    i.press_key(Key::Space).unwrap();
    i.type_key(Keystroke::new("!", false, false).unwrap())
        .unwrap();
    i.type_key(Keystroke::new("a", false, true).unwrap())
        .unwrap();
    i.input_text("你好").unwrap();
    assert!(i.next_frame().is_err());
    assert_eq!(i.mirror_error(), Some("mock frame failure (-4)"));
    assert!(!i.capabilities().touch);
    i.start_mirror().unwrap();
    assert_eq!(i.mirror_error(), None);
    assert!(i.next_frame().unwrap().is_some());
    assert!(!i.poll_enable_control().unwrap());
    i.set_control(false).unwrap();
    assert!(!i.capabilities().touch);
    i.set_control(true).unwrap();
    assert!(i.capabilities().touch);
    i.stop_mirror().unwrap();
    assert!(!i.capabilities().touch);
    i.disconnect().unwrap();
    std::fs::remove_file(&helper).unwrap();
    let symbols = helper.with_extension("pdb");
    if symbols.is_file() {
        std::fs::remove_file(symbols).unwrap();
    }
    for _ in 0..20 {
        if std::fs::remove_dir(&dir).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    std::fs::remove_dir(dir).unwrap();
}
