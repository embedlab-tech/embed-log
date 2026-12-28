//! Helpers shared by the serial-switch acceptance tests of the binary.
//!
//! `Server` runs the real `embed-log run` with a temporary config; `Device` simulates a board behind
//! a pty (the test keeps the master); `Client` opens a virtual port like a station.
#![allow(dead_code)]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use serialport::{SerialPort, TTYPort};
use tokio_tungstenite::tungstenite::Message;

pub const T: Duration = Duration::from_secs(4);
pub const QUIET: Duration = Duration::from_millis(400);

pub fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_embed-log"))
}

pub fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("el-acc-{tag}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn eventually(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    f()
}

pub struct Device {
    pub master: TTYPort,
    _slave: TTYPort,
    pub path: String,
}

impl Device {
    pub fn new() -> Device {
        let (mut master, slave) = TTYPort::pair().expect("pty pair");
        master.set_timeout(Duration::from_millis(20)).unwrap();
        let path = slave.name().expect("pty slave name");
        Device {
            master,
            _slave: slave,
            path,
        }
    }

    pub fn send(&mut self, data: &[u8]) {
        self.master.write_all(data).unwrap();
        self.master.flush().unwrap();
    }

    pub fn recv(&mut self, want: usize, within: Duration) -> Vec<u8> {
        let deadline = Instant::now() + within;
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while got.len() < want && Instant::now() < deadline {
            if let Ok(n) = self.master.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
        }
        got
    }

    pub fn drain(&mut self, within: Duration) -> Vec<u8> {
        self.recv(usize::MAX, within)
    }
}

pub struct Client {
    file: File,
    rx: mpsc::Receiver<Vec<u8>>,
}

impl Client {
    pub fn open(link: &Path) -> Client {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(link)
            .unwrap_or_else(|e| panic!("open virtual port {}: {e}", link.display()));
        let mut reader = file.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Client { file, rx }
    }

    pub fn send(&mut self, data: &[u8]) {
        self.file.write_all(data).unwrap();
        self.file.flush().unwrap();
    }

    pub fn recv(&mut self, want: usize, within: Duration) -> Vec<u8> {
        let deadline = Instant::now() + within;
        let mut got = Vec::new();
        while got.len() < want {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.rx.recv_timeout(left) {
                Ok(chunk) => got.extend_from_slice(&chunk),
                Err(_) => break,
            }
        }
        got
    }

    pub fn drain(&mut self, within: Duration) -> Vec<u8> {
        self.recv(usize::MAX, within)
    }
}

/// A running `embed-log run` with a config written from `body` (everything after `version`,
/// `server` and `logs`, which the helper sets).
pub struct Server {
    pub child: Child,
    pub port: u16,
    pub dir: PathBuf,
    pub url: String,
}

impl Server {
    pub fn config_text(port: u16, body: &str) -> String {
        format!("version: 2\nserver:\n  listen: 127.0.0.1:{port}\nlogs:\n  dir: ./logs\n{body}")
    }

    /// Start and wait until the HTTP endpoint answers. Panics with the server output on failure.
    pub fn start(tag: &str, body: &str) -> Server {
        let dir = temp_dir(tag);
        let port = free_port();
        std::fs::write(dir.join("embed-log.yml"), Self::config_text(port, body)).unwrap();
        let log = File::create(dir.join("server.out")).unwrap();
        let child = Command::new(binary())
            .args(["run", "--config", "embed-log.yml", "--no-open-browser"])
            .current_dir(&dir)
            .env("EMBED_LOG_RUNTIME_DIR", dir.join("runtime"))
            .env_remove("EMBED_LOG_INSTANCE")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}");
        let mut server = Server {
            child,
            port,
            dir,
            url,
        };
        let health = format!("{}/api/health", server.url);
        let up = eventually(Duration::from_secs(15), || {
            reqwest::blocking::get(&health)
                .map(|r| r.status().is_success())
                .unwrap_or(false)
        });
        if !up {
            let _ = server.child.kill();
            panic!("embed-log did not start:\n{}", server.output());
        }
        server
    }

    pub fn output(&self) -> String {
        std::fs::read_to_string(self.dir.join("server.out")).unwrap_or_default()
    }

    /// One control command over /api/v1/control; returns the answer with the same `id`.
    pub fn control(&self, mut command: Value) -> Value {
        command["id"] = Value::from("acc");
        let url = format!("ws://127.0.0.1:{}/api/v1/control", self.port);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let (ws, _) = tokio_tungstenite::connect_async(&url)
                .await
                .expect("control ws");
            let (mut tx, mut rx) = ws.split();
            tx.send(Message::Text(command.to_string())).await.unwrap();
            let answer = tokio::time::timeout(Duration::from_secs(15), async {
                while let Some(Ok(msg)) = rx.next().await {
                    if let Message::Text(text) = msg {
                        let value: Value = serde_json::from_str(&text).unwrap();
                        if value["id"] == "acc" {
                            return value;
                        }
                    }
                }
                panic!("control ws closed without an answer");
            })
            .await
            .expect("control answer within 15 s");
            answer
        })
    }

    /// `embed-log <args> --url <this server>`.
    pub fn cli(&self, args: &[&str]) -> Output {
        Command::new(binary())
            .args(args)
            .args(["--url", &self.url])
            .env("EMBED_LOG_RUNTIME_DIR", self.dir.join("runtime"))
            .env_remove("EMBED_LOG_INSTANCE")
            .output()
            .unwrap()
    }

    /// The active session directory (the newest under logs/).
    pub fn session_dir(&self) -> PathBuf {
        let logs = self.dir.join("logs");
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&logs)
            .unwrap_or_else(|e| panic!("{}: {e}", logs.display()))
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs.pop().expect("a session directory")
    }

    /// Records of combined.jsonl (source_id, message, ...).
    pub fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(self.session_dir().join("combined.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn messages_of(&self, source: &str) -> Vec<String> {
        self.records()
            .into_iter()
            .filter(|r| r["source_id"] == source)
            .map(|r| r["message"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    pub fn marker_labels(&self) -> Vec<String> {
        let text =
            std::fs::read_to_string(self.session_dir().join("markers.json")).unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        value["markers"]
            .as_array()
            .map(|m| {
                m.iter()
                    .filter_map(|m| m["label"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Graceful stop (SIGINT, as Ctrl-C), waiting for the process.
    pub fn stop(mut self) -> String {
        let _ = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return self.output();
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        panic!("embed-log did not stop on SIGINT:\n{}", self.output());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
        }
    }
}

pub fn find<'a>(list: &'a Value, name: &str) -> &'a Value {
    list.as_array()
        .and_then(|items| items.iter().find(|item| item["name"] == name))
        .unwrap_or_else(|| panic!("no entry named {name:?} in {list}"))
}

/// SLIP frame with a UDP header (ports 5683 -> 5683, checksum 0) and a CoAP CON GET /core.
pub fn coap_get_core(message_id: u16) -> Vec<u8> {
    let coap = [
        0x40,
        0x01,
        (message_id >> 8) as u8,
        message_id as u8,
        0xb4, // option 11 (Uri-Path), length 4
        b'c',
        b'o',
        b'r',
        b'e',
    ];
    let len = (8 + coap.len()) as u16;
    let mut frame = vec![
        0xc0,
        0x16,
        0x33,
        0x16,
        0x33,
        (len >> 8) as u8,
        len as u8,
        0,
        0,
    ];
    frame.extend_from_slice(&coap);
    frame.push(0xc0);
    frame
}

/// The desk config of design section 4 for ports behind `rdr` and `ctrl`, links in `dir`.
pub fn desk_config(rdr: &Device, ctrl: &Device, dir: &Path) -> String {
    format!(
        "serial:\n  ports:\n    RDR_COM:\n      path: {}\n    CTRL_COM:\n      path: {}\n  virtual:\n    RDR_STATION:\n      link: {}\n    CTRL_STATION:\n      link: {}\n  routes:\n    RDR: {{ a: RDR_COM, b: RDR_STATION, enabled: true }}\n    CTRL: {{ a: CTRL_COM, b: CTRL_STATION, enabled: true }}\n    LINK: {{ a: RDR_COM, b: CTRL_COM }}\n",
        rdr.path,
        ctrl.path,
        dir.join("rdr-com").display(),
        dir.join("ctrl-com").display(),
    )
}
