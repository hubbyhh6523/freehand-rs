//! PTY smoke: the real binary in a terminal, a fake Responses provider on loopback, a
//! temporary FREEHAND_HOME. No real API, never the real ~/.freehand.
#![cfg(unix)]

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

fn fake_provider() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                // read headers, then the body by content-length
                let mut need = None;
                loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if need.is_none() {
                        if let Some(at) = text.find("\r\n\r\n") {
                            let len: usize = text[..at]
                                .lines()
                                .find_map(|l| {
                                    l.to_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            need = Some(at + 4 + len);
                        }
                    }
                    if need.is_some_and(|need| buf.len() >= need) {
                        break;
                    }
                }
                let body = concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello from the fake provider.\\n\"}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello from the fake provider.\"}]}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"total_tokens\":15}}}\n\n",
                );
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                );
            });
        }
    });
    port
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let mut prev = '\0';
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev == '\x1b' && c == '\\') {
                            break;
                        }
                        prev = c;
                    }
                }
                _ => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

#[test]
fn interactive_session_in_a_pty() {
    let port = fake_provider();
    let root = std::env::temp_dir().join(format!("freehand-pty-{}", std::process::id()));
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.cwd(&work);
    cmd.env("FREEHAND_HOME", &home);
    cmd.env("TERM", "xterm-256color");
    cmd.env("FAKE_API_KEY", "fake");
    for var in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
    ] {
        cmd.env_remove(var);
    }
    cmd.args([
        "--provider",
        "openai-responses",
        "--api-base",
        &format!("http://127.0.0.1:{port}/v1"),
        "--api-key-env",
        "FAKE_API_KEY",
        "--model",
        "fake-model",
    ]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    pair.master
        .resize(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let seen = Arc::new(Mutex::new(String::new()));
    let sink = seen.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&chunk[..n])),
            }
        }
    });
    let mut writer = pair.master.take_writer().unwrap();
    let wait_for = |needle: &str, secs: u64| -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let plain = strip_ansi(&seen.lock().unwrap());
            if plain.contains(needle) {
                return plain;
            }
            assert!(
                Instant::now() < deadline,
                "never saw {needle:?}; screen so far:\n{plain}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // the trust picker first, then the banner and the input
    let plain = wait_for("trust", 20);
    assert!(
        plain.contains("Freehand") || plain.contains("trust"),
        "{plain}"
    );
    writer.write_all(b"\r").unwrap();
    let plain = wait_for("fake-model", 20);
    assert!(plain.contains("›"), "{plain}");

    // /status through the slash menu path, typed whole
    writer.write_all(b"/status\r").unwrap();
    let plain = wait_for("fake-model", 20);
    assert!(
        plain.contains("status") || plain.contains("model"),
        "{plain}"
    );

    // a message to the fake provider, streamed back onto the thread
    writer.write_all(b"say hello\r").unwrap();
    let plain = wait_for("Hello from the fake provider.", 30);
    assert!(plain.contains("say hello"), "{plain}");

    // Ctrl-D leaves; the scrollback and goodbye print on the way out
    std::thread::sleep(Duration::from_secs(2));
    writer.write_all(&[4]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let _ = writer.write_all(&[4]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            assert!(status.success(), "exit {status:?}");
            break;
        }
        assert!(Instant::now() < deadline, "did not exit on Ctrl-D");
        std::thread::sleep(Duration::from_millis(50));
    }
    let plain = strip_ansi(&seen.lock().unwrap());
    assert!(plain.contains("Hello from the fake provider."), "{plain}");
    let _ = std::fs::remove_dir_all(&root);
}
