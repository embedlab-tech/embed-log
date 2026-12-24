//! Exercise independent async UART sources through pseudo-terminals.
use super::*;
use serialport::SerialPort;
use std::io::Write;
use tokio::time::timeout;

/// Write to a PTY master without blocking a runtime worker thread.
fn feed(master: &mut serialport::TTYPort, data: &[u8]) {
    tokio::task::block_in_place(|| master.write_all(data).unwrap());
}

/// Unique per call even when the clock has only microsecond resolution (macOS)
/// and several tests start in the same instant.
fn unique_suffix() -> String {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

fn normal_record() -> Vec<u8> {
    let mut wire = vec![0, 0x30, 8, 0, 0, 0];
    wire.extend(1u32.to_le_bytes());
    wire.extend(42u32.to_le_bytes());
    wire.extend([2, 0, 0, 0]);
    wire.extend(0x1000u32.to_le_bytes());
    wire
}

// Multi-thread: a PTY write can block in the kernel until the UART task
// drains the slave. On a current-thread runtime that write would also stop
// the task that drains it (macOS PTY buffers are ~1 KiB): a silent deadlock
// that no tokio::time::timeout can interrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_source_does_not_block_peer_or_boot_output() {
    let path =
        std::env::temp_dir().join(format!("embed-log-pty-dictionary-{}.json", unique_suffix()));
    std::fs::write(&path, r#"{"version":3,"target":{"bits":32,"little_endianness":true},"arch":"arm","log_subsys":{"log_instances":{"1":{"name":"app"}}},"string_mappings":{"4096":"alive"}}"#).unwrap();
    let (mut master_a, mut port_a) = serialport::TTYPort::pair().unwrap();
    let (mut master_b, mut port_b) = serialport::TTYPort::pair().unwrap();
    port_a.set_timeout(Duration::from_millis(100)).unwrap();
    port_b.set_timeout(Duration::from_millis(100)).unwrap();
    let (tx, mut rx) = mpsc::channel::<LogEntry>(1024);
    let source_a = UartSource::from_port("device-a", Box::new(port_a), "zephyr-dict")
        .with_parser_database(Some(path.to_string_lossy().into_owned()));
    let source_b = UartSource::from_port("device-b", Box::new(port_b), "zephyr-dict")
        .with_parser_database(Some(path.to_string_lossy().into_owned()));
    let task_a = tokio::spawn(Box::new(source_a).run(tx.clone()));
    let task_b = tokio::spawn(Box::new(source_b).run(tx));
    let good = normal_record();
    // A plausible stale header advertises 65535 missing hexdump bytes.
    let mut stale = good.clone();
    stale[4..6].copy_from_slice(&65535u16.to_le_bytes());
    feed(&mut master_a, &stale);
    feed(&mut master_b, &good);
    let first = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.source, "device-b");
    assert!(first.message.contains("app: alive"));
    feed(
        &mut master_a,
        b"*** Booting firmware ***\r\nBOOT COMPLETE\r\n",
    );
    let waiting_since = tokio::time::Instant::now();
    let mut abandonments = 0;
    timeout(Duration::from_secs(7), async {
        loop {
            let entry = rx.recv().await.expect("UART tasks stopped");
            if entry.message.contains("abandoned after 5 s idle") {
                abandonments += 1;
            }
            if entry.source == "device-a" && entry.message.contains("BOOT COMPLETE") {
                break;
            }
        }
    })
    .await
    .expect("boot banner trapped behind stale BIN length");
    assert!(waiting_since.elapsed() >= Duration::from_secs(5));
    assert_eq!(abandonments, 1);
    // Drain a burst, then require fresh output from both independent sources.
    const BURST_SIZE: usize = 128;
    for _ in 0..BURST_SIZE {
        feed(&mut master_a, &good);
    }
    let burst = timeout(Duration::from_secs(3), async {
        let mut count = 0;
        while count < BURST_SIZE {
            let entry = rx.recv().await.unwrap();
            if entry.source == "device-a" && entry.message.contains("app: alive") {
                count += 1;
            }
        }
        count
    })
    .await
    .expect("burst stalled");
    assert_eq!(burst, BURST_SIZE);
    feed(&mut master_b, &good);
    feed(&mut master_a, &good);
    let mut sources = std::collections::HashSet::new();
    timeout(Duration::from_secs(2), async {
        while sources.len() < 2 {
            let entry = rx.recv().await.unwrap();
            if entry.message.contains("app: alive") {
                sources.insert(entry.source);
            }
        }
    })
    .await
    .expect("one source stopped after the burst");
    task_a.abort();
    task_b.abort();
    let _ = task_a.await;
    let _ = task_b.await;
    drop((master_a, master_b));
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dictionary_config_keeps_plaintext_shell_tx_and_replies() {
    use std::io::Read;

    for available in [true, false] {
        for parser_type in ["zephyr-dict", "zephyr-dict-hex"] {
            let path = test_dictionary("plaintext-shell");
            if !available {
                std::fs::remove_file(&path).unwrap();
            }
            let (mut master, mut slave) = serialport::TTYPort::pair().unwrap();
            master.set_timeout(Duration::from_secs(1)).unwrap();
            slave.set_timeout(Duration::from_millis(100)).unwrap();
            let (tx, mut rx) = mpsc::channel(64);
            let (cmd_tx, cmd_rx) = mpsc::channel(4);
            let source = UartSource::from_port("dut", Box::new(slave), parser_type)
                .with_parser_database(Some(path.to_string_lossy().into_owned()))
                .with_tx_receiver(cmd_rx);
            let task = tokio::spawn(Box::new(source).run(tx));
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            cmd_tx
                .send(TxCommand {
                    data: b"help\n".to_vec(),
                    origin: "test".into(),
                    line_ending: true,
                    ack: Some(ack_tx),
                })
                .await
                .unwrap();
            assert_eq!(
                timeout(Duration::from_secs(2), ack_rx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                5
            );
            let mut wire = [0; 5];
            tokio::task::block_in_place(|| master.read_exact(&mut wire)).unwrap();
            assert_eq!(&wire, b"help\r");
            feed(&mut master, b"help\r\nAvailable commands\r\nuart:~$ ");
            let result = timeout(Duration::from_secs(3), async {
                let mut reply = false;
                while let Some(entry) = rx.recv().await {
                    if entry.source == "dut" && entry.message.contains("Available commands") {
                        reply = true;
                    }
                    if reply && entry.source == "dut" && entry.message.contains("uart:~$") {
                        return;
                    }
                }
                panic!("source stopped before the shell reply");
            })
            .await;
            task.abort();
            let _ = task.await;
            drop((master, cmd_tx));
            if available {
                std::fs::remove_file(&path).unwrap();
            }
            assert!(
                result.is_ok(),
                "shell reply lost: {parser_type}, dictionary available={available}"
            );
        }
    }
}

fn test_dictionary(label: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("embed-log-{label}-{}.json", unique_suffix()));
    std::fs::write(&path, r#"{"version":3,"target":{"bits":32,"little_endianness":true},"arch":"arm","log_subsys":{"log_instances":{"1":{"name":"app"}}},"string_mappings":{"4096":"alive"}}"#).unwrap();
    path
}

async fn expect_alive(rx: &mut mpsc::Receiver<LogEntry>) {
    let entry = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(entry.message.contains("app: alive"), "{}", entry.message);
}

// Multi-thread: a PTY write can block in the kernel until the UART task
// drains the slave. On a current-thread runtime that write would also stop
// the task that drains it (macOS PTY buffers are ~1 KiB): a silent deadlock
// that no tokio::time::timeout can interrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uart_soft_idle_keeps_header_and_activity_restarts_hard_deadline() {
    let path = test_dictionary("idle");
    let (mut master, mut slave) = serialport::TTYPort::pair().unwrap();
    slave.set_timeout(Duration::from_millis(100)).unwrap();
    let (tx, mut rx) = mpsc::channel(64);
    let source = UartSource::from_port("dut", Box::new(slave), "zephyr-dict")
        .with_parser_database(Some(path.to_string_lossy().into_owned()));
    let task = tokio::spawn(Box::new(source).run(tx));
    let good = normal_record();
    feed(&mut master, &good);
    expect_alive(&mut rx).await;
    feed(&mut master, &good[..14]);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(rx.try_recv().is_err(), "soft idle destroyed a valid header");
    feed(&mut master, &good[14..]);
    expect_alive(&mut rx).await;
    // A second partial read resets elapsed silence, even after several idle ticks.
    feed(&mut master, &good[..14]);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    feed(&mut master, &good[14..18]);
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!(
        rx.try_recv().is_err(),
        "deadline was not reset by received bytes"
    );
    feed(&mut master, &good[18..]);
    feed(&mut master, &[1, 69, 0]);
    expect_alive(&mut rx).await;
    let drop = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(drop.message, "--- 69 messages dropped ---");
    task.abort();
    let _ = task.await;
    std::fs::remove_file(path).unwrap();
}

#[cfg(target_os = "linux")]
// Multi-thread: a PTY write can block in the kernel until the UART task
// drains the slave. On a current-thread runtime that write would also stop
// the task that drains it (macOS PTY buffers are ~1 KiB): a silent deadlock
// that no tokio::time::timeout can interrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uart_reconnect_recreates_parser_and_accepts_delayed_record() {
    let path = test_dictionary("reconnect");
    let link = path.with_extension("tty");
    let (mut old_master, old_slave) = serialport::TTYPort::pair().unwrap();
    let old_name = old_slave.name().unwrap();
    std::os::unix::fs::symlink(old_name, &link).unwrap();
    drop(old_slave);
    let (tx, mut rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel(4);
    let source = UartSource::new_with_parser("dut", link.to_string_lossy(), 115200, "zephyr-dict")
        .with_parser_database(Some(path.to_string_lossy().into_owned()))
        .with_tx_receiver(cmd_rx);
    let task = tokio::spawn(Box::new(source).run(tx));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let good = normal_record();
    feed(&mut old_master, &good);
    expect_alive(&mut rx).await;
    feed(&mut old_master, &good[..14]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (mut master, slave) = serialport::TTYPort::pair().unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(slave.name().unwrap(), &link).unwrap();
    drop(slave);
    drop(old_master);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // No old pending header or old deadline may leak into the new parser.
    feed(&mut master, &good);
    expect_alive(&mut rx).await;
    feed(&mut master, &good[..14]);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(rx.try_recv().is_err());
    feed(&mut master, &good[14..]);
    feed(&mut master, &[1, 69, 0]);
    expect_alive(&mut rx).await;
    let drop = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(drop.message, "--- 69 messages dropped ---");
    // TX must use the replacement handle, not the disconnected port.
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(TxCommand {
            data: b"help\n".to_vec(),
            origin: "test".into(),
            line_ending: true,
            ack: Some(ack_tx),
        })
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), ack_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        5
    );
    master.set_timeout(Duration::from_secs(1)).unwrap();
    let mut bytes = [0; 5];
    tokio::task::block_in_place(|| std::io::Read::read_exact(&mut master, &mut bytes)).unwrap();
    assert_eq!(&bytes, b"help\r");
    task.abort();
    let _ = task.await;
    std::fs::remove_file(link).unwrap();
    std::fs::remove_file(path).unwrap();
}

#[cfg(target_os = "linux")]
fn trace_cobs(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut block: Vec<u8> = Vec::new();
    for &b in data {
        if b == 0 {
            out.push(block.len() as u8 + 1);
            out.extend_from_slice(&block);
            block.clear();
        } else {
            block.push(b);
            if block.len() == 254 {
                out.push(0xFF);
                out.extend_from_slice(&block);
                block.clear();
            }
        }
    }
    out.push(block.len() as u8 + 1);
    out.extend_from_slice(&block);
    out
}

#[cfg(target_os = "linux")]
fn trace_frame(kind: u8, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut raw = vec![kind];
    raw.extend_from_slice(&seq.to_le_bytes());
    raw.extend_from_slice(&0u32.to_le_bytes());
    raw.extend_from_slice(payload);
    let mut crc: u16 = 0xFFFF;
    for &b in &raw {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    raw.extend_from_slice(&crc.to_le_bytes());
    let mut enc = trace_cobs(&raw);
    enc.push(0);
    enc
}

#[cfg(target_os = "linux")]
// Multi-thread: a PTY write can block in the kernel until the UART task
// drains the slave. On a current-thread runtime that write would also stop
// the task that drains it (macOS PTY buffers are ~1 KiB): a silent deadlock
// that no tokio::time::timeout can interrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_disconnect_persists_dirty_gaps_and_clocks() {
    use sha2::{Digest, Sha256};

    let metadata = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/acceptance/trace/data/metadata-v4.5.0"),
    )
    .unwrap();
    let digest = Sha256::digest(&metadata);
    let mut hash = [0u8; 8];
    hash.copy_from_slice(&digest[..8]);

    let dir = std::env::temp_dir().join(format!("embed-log-trace-uptime-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let manager = std::sync::Arc::new(std::sync::Mutex::new(
        crate::trace_live::TraceManager::new(
            &dir,
            vec![crate::trace_live::TraceSpec {
                source: "dut".to_string(),
                metadata_bytes: metadata,
                link: "stream".to_string(),
            }],
        )
        .unwrap(),
    ));

    let link = dir.join("dut.tty");
    let (mut old_master, old_slave) = serialport::TTYPort::pair().unwrap();
    std::os::unix::fs::symlink(old_slave.name().unwrap(), &link).unwrap();
    drop(old_slave);
    let (tx, _rx) = mpsc::channel(64);
    let mut source = UartSource::new_with_parser("dut", link.to_string_lossy(), 115200, "text");
    source.set_trace_manager(manager.clone());
    let task = tokio::spawn(Box::new(source).run(tx));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut info_payload = vec![1, 0];
    info_payload.extend_from_slice(&1u32.to_le_bytes());
    info_payload.extend_from_slice(&0u64.to_le_bytes());
    info_payload.extend_from_slice(&0u64.to_le_bytes());
    info_payload.extend_from_slice(&10_000u32.to_le_bytes());
    info_payload.extend_from_slice(&hash);
    let frames = [
        trace_frame(3, 0, &info_payload),
        trace_frame(1, 1, b"A"),
        trace_frame(1, 3, b"B"),
    ]
    .concat();
    feed(&mut old_master, &frames);

    let ctf = dir.join("dut.ctf");
    timeout(Duration::from_secs(2), async {
        loop {
            if std::fs::read(&ctf).ok().as_deref() == Some(b"AB") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("trace events were not written");
    // Drop the PTY right away, while trace.json is still inside its save window.
    drop(old_master);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!task.is_finished(), "source should be reconnecting");
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("dut.trace.json")).unwrap())
            .unwrap();
    assert_eq!(saved["gaps"].as_array().unwrap().len(), 1, "{saved}");
    assert_eq!(saved["gaps"][0]["offset"], 1);
    assert_eq!(saved["clocks"].as_array().unwrap().len(), 1, "{saved}");

    task.abort();
    let _ = task.await;
    let _ = std::fs::remove_dir_all(dir);
}
