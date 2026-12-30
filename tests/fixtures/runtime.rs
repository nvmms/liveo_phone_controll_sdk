// Test-only protocol peer. Compiled into a temporary directory by tests/runtime.rs.
use std::io::{self, BufRead, Read, Write};
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    match args.first().map(String::as_str) {
        Some("devices") => println!("List of devices attached\nA device model:Mock transport_id:8"),
        Some("-t") => {
            assert_eq!(args[1], "8");
            match args[2].as_str() {
                "get-state" => println!("device"),
                "get-serialno" => println!("A"),
                "exec-out" if args[3] == "uiautomator" => {
                    println!(r#"<hierarchy><node text="one"/></hierarchy>"#)
                }
                "exec-out" if args[3] == "screencap" => {
                    out.write_all(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x20\0\0\0\x40\0\0\0\0\0IEND\xaeB\x60\x82").unwrap();
                }
                "push" => assert!(std::path::Path::new(&args[3]).is_file()),
                "forward" if args[3] == "tcp:0" => println!(
                    "{}",
                    std::env::current_exe()
                        .unwrap()
                        .file_stem()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .strip_prefix("mock")
                        .unwrap()
                ),
                "forward" => assert_eq!(args[3], "--remove"),
                "shell" if args[3].starts_with("CLASSPATH=") => {
                    std::thread::sleep(std::time::Duration::from_secs(12))
                }
                "shell" if args[3].starts_with("while read") => {
                    for (index, line) in input.lines().enumerate() {
                        assert_eq!(line.unwrap(), "1");
                        if index != 1 {
                            writeln!(out, "mCurrentFocus=Window{{abc u0 org.example/.Sample}}")
                                .unwrap();
                        }
                        writeln!(out, "LYVO_END").unwrap();
                        out.flush().unwrap();
                    }
                }
                "shell" if args[3].starts_with("dumpsys") => {
                    println!("mCurrentFocus=Window{{abc u0 org.example/.Sample}}")
                }
                "shell" if args[3] == "input" => {}
                _ => panic!(),
            }
        }
        Some("--usb") => {
            assert_eq!(args[4], "00008110-0011223344556677");
            writeln!(out,r#"{{"event":"ready","udid":"00008110-0011223344556677","gateOpen":true,"authMode":"usb","generation":2,"protocol":2,"transport":"usb","capabilities":["iphoneMirror.usb_touch.v2","iphoneMirror.usb_keyboard.v1","iphoneMirror.clipboard.rpc.v1"]}}"#).unwrap();
            let mut prefix = [0; 4];
            let mut seen = vec![];
            let mut keys = Vec::new();
            while input.read_exact(&mut prefix).is_ok() {
                let mut bytes = vec![0; u32::from_le_bytes(prefix) as usize];
                input.read_exact(&mut bytes).unwrap();
                let msg = String::from_utf8(bytes).unwrap();
                assert!(msg.contains(r#""generation":2"#) && msg.contains("iphoneMirror.touch.v2"));
                assert!(!msg.contains("button_event"));
                if msg.contains("touch_batch") {
                    assert_eq!(msg.contains(r#""edgeSwipe":true"#), seen.len() < 4);
                    if seen.is_empty() {
                        assert!(msg.contains(r#""normalizedY":0.995"#));
                    }
                    let action = msg
                        .split_once(r#""action":""#)
                        .unwrap()
                        .1
                        .split('"')
                        .next()
                        .unwrap();
                    seen.push(action.to_owned());
                }
                if msg.contains("keyboard_batch") {
                    let usages = msg
                        .split_once(r#""usages":["#)
                        .unwrap()
                        .1
                        .split(']')
                        .next()
                        .unwrap();
                    assert_eq!(msg.contains(r#""releaseAll":true"#), usages.is_empty());
                    keys.push(usages.to_string());
                }
                if msg.contains("paste_text") {
                    assert_eq!(seen, ["down", "move", "move", "up", "down", "move", "up"]);
                    assert_eq!(keys, ["44", "", "225", "30,225", "", "227", "4,227", ""]);
                    assert!(msg.contains("你好"));
                    let id = msg
                        .split_once(r#""requestId":""#)
                        .unwrap()
                        .1
                        .split('"')
                        .next()
                        .unwrap();
                    writeln!(out,r#"{{"event":"clipboard_result","generation":1,"success":false,"requestId":"{id}"}}"#).unwrap();
                    writeln!(out,r#"{{"event":"clipboard_result","generation":2,"success":true,"requestId":"{id}"}}"#).unwrap();
                }
                out.flush().unwrap();
            }
        }
        Some("--foreground") => {
            for line in input.lines() {
                let line = line.unwrap();
                if line.contains("udid") {
                    writeln!(out, r#"{{"event":"foreground","appId":"sample"}}"#).unwrap();
                } else if line.contains("refreshForeground") {
                    let id: u64 = line
                        .split_once(r#""refreshId":"#)
                        .unwrap()
                        .1
                        .split([',', '}'])
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    writeln!(
                        out,
                        r#"{{"event":"foreground","appId":"stale","refreshId":0}}"#
                    )
                    .unwrap();
                    writeln!(out, r#"{{"event":"foreground","appId":"sample2","uncertain":{},"refreshId":{id}}}"#, id == 1).unwrap();
                } else {
                    writeln!(out,r#"{{"event":"nodes","id":1,"appId":"sample","stale":false,"nodes":[{{"role":"label","label":"demo"}}]}}"#).unwrap();
                }
                out.flush().unwrap();
            }
        }
        None => {
            let mut sent_frame = false;
            for line in input.lines() {
                let s = line.unwrap();
                if s.contains("devices") {
                    writeln!(out,r#"{{"ok":true,"devices":[{{"id":"00008110-0011223344556677","ready":true}}]}}"#).unwrap();
                } else if s.contains("quit") {
                    writeln!(out, r#"{{"ok":true}}"#).unwrap();
                    break;
                } else if s.contains("open") {
                    assert!(s.contains("00008110-0011223344556677"));
                    writeln!(out, r#"{{"ok":true}}"#).unwrap();
                } else if sent_frame
                    && s.contains(r#""maxWidth":1"#)
                    && s.contains(r#""maxHeight":1"#)
                {
                    writeln!(out,r#"{{"ok":true,"bytes":4,"width":1,"height":1,"orientation":0,"muxPort":5000}}"#).unwrap();
                    out.write_all(&[1u8; 4]).unwrap();
                } else if sent_frame {
                    writeln!(out, r#"{{"ok":false,"error":"mock frame failure (-4)"}}"#).unwrap();
                } else {
                    sent_frame = true;
                    writeln!(out,r#"{{"ok":true,"bytes":80000,"width":100,"height":200,"orientation":0,"muxPort":5000}}"#).unwrap();
                    out.write_all(&[1u8; 80000]).unwrap();
                }
                out.flush().unwrap();
            }
        }
        _ => panic!(),
    }
}
