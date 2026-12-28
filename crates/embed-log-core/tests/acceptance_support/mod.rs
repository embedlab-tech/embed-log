//! Helpers shared by the serial-switch acceptance tests.
//!
//! A "physical port" is simulated with a pty pair: the test keeps the master (the device side) and
//! gives embed-log the slave path. A "virtual port client" opens the symlink embed-log publishes, as
//! a station would.
#![allow(dead_code)]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serialport::{SerialPort, TTYPort};

/// A simulated device behind a pty: write to it as the device, read what the host sent to it.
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

    /// Read until `want` bytes arrived or `within` passed; returns what arrived.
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

    /// Everything that arrives within `within` (to prove that nothing arrives).
    pub fn drain(&mut self, within: Duration) -> Vec<u8> {
        self.recv(usize::MAX, within)
    }
}

/// A program that opened a virtual port (through its symlink), like a station.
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
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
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

/// A fresh temporary directory (removed by the OS temp cleaner; tests use unique names).
pub fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("el-acc-{tag}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Poll `f` until it returns true or `within` passed.
pub fn eventually(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    f()
}

/// Bytes that a line discipline in cooked mode would change or swallow (raw transport check).
pub const AWKWARD: &[u8] = &[
    0xc0, 0x00, 0x0a, 0x0d, 0x03, 0x04, 0x11, 0x13, 0x7f, 0xdb, 0xdc, 0xff, 0x41,
];

pub const T: Duration = Duration::from_secs(3);
pub const QUIET: Duration = Duration::from_millis(400);

pub fn find<'a>(list: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    list.as_array()
        .and_then(|items| items.iter().find(|item| item["name"] == name))
        .unwrap_or_else(|| panic!("no entry named {name:?} in {list}"))
}
