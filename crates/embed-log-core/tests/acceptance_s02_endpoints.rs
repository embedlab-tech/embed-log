//! S02: endpoints. Physical port with reconnect, virtual pty published at a stable symlink.
//! Design: docs/design/serial-switch.md sections 3.1 and 3.2.
#![cfg(unix)]
#![allow(clippy::err_expect)]

mod acceptance_support;

use std::time::Duration;

use acceptance_support::{eventually, temp_dir, Client, Device, AWKWARD, QUIET, T};
use embed_log_core::serial::Endpoint;

/// Read from an endpoint until `want` bytes arrived or `within` passed.
fn read_from(ep: &Endpoint, want: usize, within: Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + within;
    let mut got = Vec::new();
    while got.len() < want && std::time::Instant::now() < deadline {
        got.extend(
            ep.read_chunk(Duration::from_millis(50))
                .expect("read_chunk"),
        );
    }
    got
}

fn status(ep: &Endpoint) -> serde_json::Value {
    serde_json::to_value(ep.status()).unwrap()
}

#[test]
fn virtual_port_is_a_pty_behind_a_symlink() {
    let dir = temp_dir("s02-link");
    let link = dir.join("sub/dir/station");
    let ep = Endpoint::virtual_pty("STATION", &link).expect("create virtual port");
    assert_eq!(ep.name(), "STATION");

    let pty = ep.pty_path().expect("virtual endpoint has a pty path");
    assert!(
        pty.to_string_lossy().starts_with("/dev/"),
        "{}",
        pty.display()
    );
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        pty,
        "symlink points to the pty"
    );

    let st = status(&ep);
    assert_eq!(st["name"], "STATION");
    assert_eq!(st["kind"], "virtual");
    assert_eq!(st["link"], link.to_string_lossy().as_ref());
    assert_eq!(st["pty"], pty.to_string_lossy().as_ref());
    assert_eq!(st["state"], "open");

    ep.close();
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "close removes its symlink"
    );
    assert_eq!(status(&ep)["state"], "closed");
}

#[test]
fn virtual_port_carries_raw_bytes_both_ways() {
    let link = temp_dir("s02-raw").join("v");
    let ep = Endpoint::virtual_pty("V", &link).unwrap();
    let mut client = Client::open(&link);

    client.send(AWKWARD);
    assert_eq!(
        read_from(&ep, AWKWARD.len(), T),
        AWKWARD,
        "client -> embed-log unchanged"
    );

    ep.write_all(AWKWARD).unwrap();
    assert_eq!(
        client.recv(AWKWARD.len(), T),
        AWKWARD,
        "embed-log -> client unchanged"
    );
    assert!(client.drain(QUIET).is_empty(), "no echo or extra bytes");
    assert!(
        read_from(&ep, 1, QUIET).is_empty(),
        "no echo back to embed-log"
    );
    ep.close();
}

#[test]
fn clients_may_come_and_go() {
    let link = temp_dir("s02-reopen").join("v");
    let ep = Endpoint::virtual_pty("V", &link).unwrap();
    for round in 0..5u8 {
        let mut client = Client::open(&link);
        client.send(&[round, 0xc0, round]);
        assert_eq!(
            read_from(&ep, 3, T),
            vec![round, 0xc0, round],
            "round {round}"
        );
        drop(client);
        // With no client, reading must not fail (no EOF/EIO surfaces) and the endpoint stays open.
        assert!(read_from(&ep, 1, Duration::from_millis(150)).is_empty());
        assert_eq!(status(&ep)["state"], "open", "round {round}");
    }
    ep.close();
}

#[test]
fn existing_symlink_is_replaced_but_files_and_dirs_are_refused() {
    let dir = temp_dir("s02-refuse");
    let link = dir.join("v");
    std::os::unix::fs::symlink("/dev/null", &link).unwrap();
    let ep = Endpoint::virtual_pty("V", &link).expect("a stale symlink is replaced");
    assert_ne!(
        std::fs::read_link(&link).unwrap(),
        std::path::PathBuf::from("/dev/null")
    );
    ep.close();

    let file = dir.join("file");
    std::fs::write(&file, b"keep me").unwrap();
    let e = Endpoint::virtual_pty("F", &file)
        .err()
        .expect("a regular file is refused");
    assert!(e.to_string().contains(&*file.to_string_lossy()), "{e}");
    assert_eq!(std::fs::read(&file).unwrap(), b"keep me", "never deleted");

    let sub = dir.join("adir");
    std::fs::create_dir(&sub).unwrap();
    assert!(
        Endpoint::virtual_pty("D", &sub).is_err(),
        "a directory is refused"
    );
    assert!(sub.is_dir());
}

#[test]
fn close_leaves_a_foreign_symlink_alone() {
    let link = temp_dir("s02-foreign").join("v");
    let ep = Endpoint::virtual_pty("V", &link).unwrap();
    // Someone else re-points the link (e.g. a second embed-log): close must not remove it.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("/dev/null", &link).unwrap();
    ep.close();
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::path::PathBuf::from("/dev/null")
    );
}

#[test]
fn physical_port_reads_and_writes() {
    let mut dev = Device::new();
    let ep = Endpoint::physical("P", &dev.path, 115_200);
    assert!(
        eventually(T, || status(&ep)["state"] == "open"),
        "{}",
        status(&ep)
    );
    let st = status(&ep);
    assert_eq!(st["kind"], "physical");
    assert_eq!(st["path"], dev.path.as_str());

    dev.send(AWKWARD);
    assert_eq!(read_from(&ep, AWKWARD.len(), T), AWKWARD);
    ep.write_all(b"\xc0to-device\xc0").unwrap();
    assert_eq!(dev.recv(11, T), b"\xc0to-device\xc0");
    ep.close();
    assert_eq!(status(&ep)["state"], "closed");
}

#[test]
fn physical_port_that_is_missing_reconnects_when_it_appears() {
    let dir = temp_dir("s02-missing");
    let path = dir.join("tty");
    let ep = Endpoint::physical("P", &path.to_string_lossy(), 115_200);
    assert!(
        eventually(T, || status(&ep)["state"] == "reconnecting"),
        "{}",
        status(&ep)
    );
    assert!(
        status(&ep)["error"].is_string(),
        "the open error is reported"
    );
    assert!(
        read_from(&ep, 1, Duration::from_millis(100)).is_empty(),
        "reading does not fail"
    );

    // The device appears (here: a symlink to a fresh pty slave).
    let mut dev = Device::new();
    std::os::unix::fs::symlink(&dev.path, &path).unwrap();
    assert!(
        eventually(Duration::from_secs(4), || status(&ep)["state"] == "open"),
        "{}",
        status(&ep)
    );
    dev.send(b"back");
    assert_eq!(read_from(&ep, 4, T), b"back");
    ep.close();
}

#[test]
fn physical_port_reconnects_after_the_device_goes_away() {
    let dir = temp_dir("s02-replug");
    let path = dir.join("tty");
    let first = Device::new();
    std::os::unix::fs::symlink(&first.path, &path).unwrap();
    let ep = Endpoint::physical("P", &path.to_string_lossy(), 115_200);
    assert!(eventually(T, || status(&ep)["state"] == "open"));

    // Unplug: the device side disappears and the node is gone.
    drop(first);
    std::fs::remove_file(&path).unwrap();
    assert!(
        eventually(Duration::from_secs(4), || {
            let _ = ep.read_chunk(Duration::from_millis(20));
            status(&ep)["state"] == "reconnecting"
        }),
        "{}",
        status(&ep)
    );

    // Replug at the same path.
    let mut second = Device::new();
    std::os::unix::fs::symlink(&second.path, &path).unwrap();
    assert!(
        eventually(Duration::from_secs(4), || {
            let _ = ep.read_chunk(Duration::from_millis(20));
            status(&ep)["state"] == "open"
        }),
        "{}",
        status(&ep)
    );
    second.send(b"again");
    assert_eq!(read_from(&ep, 5, T), b"again");
    ep.close();
}
