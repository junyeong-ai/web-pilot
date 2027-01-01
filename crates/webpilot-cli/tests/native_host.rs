//! The Native Messaging host as Chrome runs it: one process per browser, all of
//! them sharing the socket the CLI connects to.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

/// A browser with the extension, reduced to the two pipes its host sees.
struct Browser {
    host: Child,
    messages: Receiver<Value>,
}

impl Browser {
    /// Start the host and wait until it has answered the extension's hello.
    fn connect(home: &Path) -> Self {
        let mut host = webpilot(home)
            .arg("chrome-extension://abcdefghijklmnopabcdefghijklmnop/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the host");
        let mut stdout = host.stdout.take().unwrap();
        let (tx, messages) = channel();
        std::thread::spawn(move || {
            let mut length = [0; 4];
            while stdout.read_exact(&mut length).is_ok() {
                let mut body = vec![0; u32::from_ne_bytes(length) as usize];
                stdout.read_exact(&mut body).expect("a whole message");
                let _ = tx.send(serde_json::from_slice(&body).expect("a JSON message"));
            }
        });
        let mut browser = Self { host, messages };
        let manifest: Value =
            serde_json::from_str(include_str!("../../../extension/manifest.json")).unwrap();
        browser.send(&json!({
            "id": 0,
            "command": { "type": "Ping", "extension_version": manifest["version"] },
        }));
        browser.receive("/result/type", "Pong");
        browser
    }

    fn send(&mut self, message: &Value) {
        let body = message.to_string();
        let stdin = self.host.stdin.as_mut().unwrap();
        stdin.write_all(&(body.len() as u32).to_ne_bytes()).unwrap();
        stdin.write_all(body.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn receive(&self, pointer: &str, value: &str) -> Value {
        loop {
            let message = self.messages.recv_timeout(WAIT).expect("a message");
            if message.pointer(pointer).and_then(Value::as_str) == Some(value) {
                return message;
            }
        }
    }

    /// Answer one `status --browser` from the CLI as this browser.
    fn answer_status(&mut self, home: &Path) {
        let cli = webpilot(home)
            .args(["status", "--browser", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the CLI");
        let request = self.receive("/command/type", "Status");
        self.send(&json!({
            "id": request["id"],
            "result": { "type": "Status", "connected": true, "mode": "browser" },
        }));
        let output = cli.wait_with_output().unwrap();
        let status: Value = serde_json::from_slice(&output.stdout).expect("JSON status");
        assert_eq!(status["connected"], true, "{status}");
    }

    fn quit(mut self) {
        drop(self.host.stdin.take());
        self.host.wait().unwrap();
    }
}

fn webpilot(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_webpilot"));
    command
        .env("WEBPILOT_HOME", home)
        .env("WEBPILOT_DATA_HOME", home.join("data"));
    command
}

#[test]
fn the_browser_that_connected_first_serves_until_it_quits() {
    let home = std::env::temp_dir().join(format!("webpilot-host-{}", std::process::id()));
    let mut first = Browser::connect(&home);
    first.answer_status(&home);

    let mut second = Browser::connect(&home);
    first.answer_status(&home);

    first.quit();
    let deadline = Instant::now() + WAIT;
    while UnixStream::connect(home.join("runtime/ipc.sock")).is_err() {
        assert!(
            Instant::now() < deadline,
            "the waiting host never took over"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    second.answer_status(&home);
    second.quit();
    let _ = std::fs::remove_dir_all(&home);
}
