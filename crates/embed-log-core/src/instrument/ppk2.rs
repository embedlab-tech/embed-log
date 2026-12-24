//! The PPK2 driver. Contract, section 8.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use serialport::{ClearBuffer, SerialPort, SerialPortType};

use embed_log_instrument::ppk2::{Command, Decoder, Metadata, Sample as DecodedSample};

use super::{
    Applied, Channel, ChannelKind, Control, ControlKind, ControlValue, Gap, GapReason,
    InstrumentDriver, InstrumentError, InstrumentInfo, InstrumentResult, Sample, SampleBlock,
};
use crate::config::policy::InstrumentMode;

const PPK2_VID: u16 = 0x1915;
const PPK2_PID: u16 = 0xc00a;
const BAUD: u32 = 115_200;
const SAMPLE_RATE: u32 = 100_000;
const SAMPLE_NS: u64 = 1_000_000_000 / SAMPLE_RATE as u64;
const READ_TIMEOUT: Duration = Duration::from_millis(20);
const METADATA_MARKER: &[u8] = b"Calibrated:";

/// How many bytes at the end of `raw` could be the start of a marker still arriving.
fn longest_prefix_suffix(raw: &[u8], marker: &[u8]) -> usize {
    let max = raw.len().min(marker.len());
    (1..=max)
        .rev()
        .find(|&len| raw[raw.len() - len..] == marker[..len])
        .unwrap_or(0)
}

/// A serial port that belongs to a PPK2.
struct FoundPort {
    name: String,
    serial: Option<String>,
    interface: Option<u8>,
}

/// One PPK2 has two serial ports; measuring uses the one with the lowest interface.
/// macOS lists every port twice, and only `cu.` opens without waiting for a carrier.
fn choose_port(mut ports: Vec<FoundPort>) -> Result<String, String> {
    ports.sort_by_key(|port| {
        (
            port.interface,
            !port.name.contains("/cu."),
            port.name.len(),
            port.name.clone(),
        )
    });
    let Some(first) = ports.first() else {
        return Err("no PPK2 found (USB id 1915:c00a)".to_string());
    };
    if ports.iter().any(|port| port.serial != first.serial) {
        let names: Vec<&str> = ports.iter().map(|port| port.name.as_str()).collect();
        return Err(format!(
            "several PPK2 found, set `path` to one of: {}",
            names.join(", ")
        ));
    }
    Ok(first.name.clone())
}

pub struct Ppk2Driver {
    info: InstrumentInfo,
    mode: InstrumentMode,
    voltage_mv: u32,
    path: String,
    port: Option<Box<dyn SerialPort>>,
    metadata: Option<Metadata>,
    decoder: Option<Decoder>,
    /// Bytes from the serial port not seen by the decoder yet.
    raw: Vec<u8>,
    /// Samples decoded while a command was waiting for its answer.
    pending: VecDeque<DecodedSample>,
    /// Samples emitted so far, including lost ones, for gap times.
    samples_seen: u64,
}

impl Ppk2Driver {
    pub fn new(mode: InstrumentMode, voltage_mv: u32, path: &str) -> Self {
        let mut controls = vec![Control {
            id: "output".to_string(),
            kind: ControlKind::Switch,
            unit: None,
            min: None,
            max: None,
        }];
        if mode == InstrumentMode::Source {
            controls.push(Control {
                id: "voltage".to_string(),
                kind: ControlKind::Number,
                unit: Some("mV".to_string()),
                min: Some(800),
                max: Some(5000),
            });
        }
        let info = InstrumentInfo {
            model: "PPK2".to_string(),
            channels: vec![
                Channel {
                    id: "current".to_string(),
                    unit: Some("A".to_string()),
                    kind: ChannelKind::Analog,
                    rate: SAMPLE_RATE,
                },
                Channel {
                    id: "D0".to_string(),
                    unit: None,
                    kind: ChannelKind::Digital,
                    rate: SAMPLE_RATE,
                },
            ],
            controls,
        };
        Self {
            info,
            mode,
            voltage_mv,
            path: path.to_string(),
            port: None,
            metadata: None,
            decoder: None,
            raw: Vec::new(),
            pending: VecDeque::new(),
            samples_seen: 0,
        }
    }

    fn resolve_path(&self) -> InstrumentResult<String> {
        if self.path != "auto" {
            return Ok(self.path.clone());
        }
        let ports = serialport::available_ports()
            .map_err(|error| InstrumentError::Other(format!("list serial ports: {error}")))?;
        let found = ports
            .into_iter()
            .filter_map(|port| match port.port_type {
                SerialPortType::UsbPort(info) if (info.vid, info.pid) == (PPK2_VID, PPK2_PID) => {
                    Some(FoundPort {
                        name: port.port_name,
                        serial: info.serial_number,
                        interface: info.interface,
                    })
                }
                _ => None,
            })
            .collect();
        choose_port(found).map_err(InstrumentError::Other)
    }

    fn reset_connection(&mut self) {
        self.port = None;
        self.metadata = None;
        self.decoder = None;
        self.raw.clear();
        self.pending.clear();
    }

    fn open_port(&mut self) -> InstrumentResult<()> {
        if self.port.is_some() {
            return Ok(());
        }
        let path = self.resolve_path()?;
        let port = serialport::new(&path, BAUD)
            .timeout(READ_TIMEOUT)
            .exclusive(true)
            .open()
            .map_err(|error| InstrumentError::Other(format!("open PPK2 port {path}: {error}")))?;
        port.clear(ClearBuffer::Input)
            .map_err(|error| InstrumentError::Other(format!("clear PPK2 input {path}: {error}")))?;
        self.port = Some(port);
        self.raw.clear();
        Ok(())
    }

    fn write_command(&mut self, command: Command) -> InstrumentResult<()> {
        let bytes = command.encode().ok_or_else(|| {
            InstrumentError::Other(format!("cannot encode PPK2 command {command:?}"))
        })?;
        let port = self.port.as_mut().ok_or(InstrumentError::Disconnected)?;
        port.write_all(&bytes)
            .map_err(|_| InstrumentError::Disconnected)
    }

    fn read_chunk(&mut self, buf: &mut [u8]) -> InstrumentResult<usize> {
        let port = self.port.as_mut().ok_or(InstrumentError::Disconnected)?;
        match port.read(buf) {
            Ok(n) => Ok(n),
            Err(error) if error.kind() == ErrorKind::TimedOut => Ok(0),
            Err(error) if error.kind() == ErrorKind::Interrupted => Ok(0),
            Err(_) => Err(InstrumentError::Disconnected),
        }
    }

    /// Reads and discards input already waiting in the port/USB queue. Best effort: a read
    /// timeout or transient port error ends the drain, and the commands were already sent.
    fn drain_input(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline {
            match self.read_chunk(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    fn decode_words(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut decoded = Vec::new();
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.push(bytes, &mut decoded);
        }
        self.pending.extend(decoded);
    }

    /// Decodes the sample bytes in `raw`, skipping any metadata answers that arrive late
    /// while the measurement stream is running.
    fn decode_raw_samples(&mut self) {
        loop {
            let marker_pos = self
                .raw
                .windows(METADATA_MARKER.len())
                .position(|window| window == METADATA_MARKER);
            if let Some(marker_pos) = marker_pos {
                if marker_pos > 0 {
                    let bytes: Vec<u8> = self.raw.drain(..marker_pos).collect();
                    self.decode_words(&bytes);
                }
                let Some(end) = Self::metadata_end_line(&self.raw) else {
                    return;
                };
                self.raw.drain(..end);
                continue;
            }
            let keep = longest_prefix_suffix(&self.raw, METADATA_MARKER);
            let decode_len = self.raw.len() - keep;
            if decode_len > 0 {
                let bytes: Vec<u8> = self.raw.drain(..decode_len).collect();
                self.decode_words(&bytes);
            }
            return;
        }
    }

    /// Finds an END line in the metadata answer at the start of `raw`.
    fn metadata_end_line(raw: &[u8]) -> Option<usize> {
        let mut pos = 0;
        while let Some(rel) = raw[pos..].iter().position(|&b| b == b'\n') {
            let nl = pos + rel;
            let line = &raw[pos..nl];
            if let Ok(text) = std::str::from_utf8(line) {
                if text.trim() == "END" {
                    return Some(nl + 1);
                }
            }
            pos = nl + 1;
        }
        None
    }

    /// Takes a complete metadata answer out of `raw`.
    ///
    /// Samples that arrived before the answer are decoded and kept; the answer bytes
    /// are removed, and any sample bytes after its newline stay in `raw`.
    fn take_metadata(&mut self) -> Option<Metadata> {
        let marker_pos = self
            .raw
            .windows(METADATA_MARKER.len())
            .position(|window| window == METADATA_MARKER);
        let Some(marker_pos) = marker_pos else {
            // Keep enough bytes in case the marker is still incomplete.
            let keep = METADATA_MARKER.len().min(self.raw.len());
            let decode_len = self.raw.len() - keep;
            if decode_len > 0 {
                let bytes: Vec<u8> = self.raw.drain(..decode_len).collect();
                self.decode_words(&bytes);
            }
            return None;
        };
        if marker_pos > 0 {
            let bytes: Vec<u8> = self.raw.drain(..marker_pos).collect();
            self.decode_words(&bytes);
        }
        let end = Self::metadata_end_line(&self.raw)?;
        let text = std::str::from_utf8(&self.raw[..end - 1]).ok()?;
        let metadata = Metadata::parse(text).ok()?;
        self.raw.drain(..end);
        Some(metadata)
    }

    fn read_metadata_until(&mut self, deadline: Instant) -> InstrumentResult<Option<Metadata>> {
        let mut buf = [0u8; 4096];
        loop {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let n = self.read_chunk(&mut buf)?;
            if n > 0 {
                self.raw.extend_from_slice(&buf[..n]);
            }
            if let Some(metadata) = self.take_metadata() {
                return Ok(Some(metadata));
            }
            if n == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Requests metadata again while waiting: the device may drop or delay an answer while
    /// the stream is stopping after a reconnect.
    fn read_metadata_retry_until(
        &mut self,
        deadline: Instant,
    ) -> InstrumentResult<Option<Metadata>> {
        let mut buf = [0u8; 4096];
        let mut next_request = Instant::now();
        loop {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if Instant::now() >= next_request {
                self.write_command(Command::ReadMetadata)?;
                next_request = Instant::now() + Duration::from_millis(100);
            }
            let n = self.read_chunk(&mut buf)?;
            if n > 0 {
                self.raw.extend_from_slice(&buf[..n]);
            }
            if let Some(metadata) = self.take_metadata() {
                return Ok(Some(metadata));
            }
            if n == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn confirm_voltage(&mut self, requested_mv: u32) -> InstrumentResult<Applied> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if Instant::now() >= deadline {
                return Ok(Applied::Sent);
            }
            self.write_command(Command::ReadMetadata)?;
            let Some(metadata) = self.read_metadata_until(deadline)? else {
                return Ok(Applied::Sent);
            };
            if metadata.voltage_mv == requested_mv {
                return Ok(Applied::Confirmed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(Applied::Sent);
            }
            self.drain_samples_for((now + Duration::from_millis(100)).min(deadline))?;
        }
    }

    /// Reads and decodes samples while waiting, so the device stream is not left unread.
    fn drain_samples_for(&mut self, until: Instant) -> InstrumentResult<()> {
        let mut buf = [0u8; 4096];
        while Instant::now() < until {
            let n = self.read_chunk(&mut buf)?;
            if n > 0 {
                self.raw.extend_from_slice(&buf[..n]);
                self.decode_raw_samples();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    fn emit_pending(&mut self) -> Option<SampleBlock> {
        if self.pending.is_empty() {
            return None;
        }
        if self.pending.front().is_some_and(|sample| sample.lost > 0) {
            let lost = self.pending.front().unwrap().lost as u64;
            let from = self.samples_seen.saturating_mul(SAMPLE_NS);
            let to = self
                .samples_seen
                .saturating_add(lost)
                .saturating_mul(SAMPLE_NS);
            self.samples_seen += lost;
            if let Some(front) = self.pending.front_mut() {
                front.lost = 0;
            }
            return Some(SampleBlock::Gap(Gap {
                from,
                to,
                lost: Some(lost),
                reason: GapReason::Samples,
            }));
        }
        let mut samples = Vec::new();
        while self.pending.front().is_some_and(|sample| sample.lost == 0) {
            let sample = self.pending.pop_front().unwrap();
            samples.push(Sample {
                amps: vec![sample.amps],
                levels: sample.levels,
            });
            self.samples_seen += 1;
        }
        Some(SampleBlock::Samples(samples))
    }

    fn begin_measurement(&mut self) -> InstrumentResult<()> {
        let Some(metadata) =
            self.read_metadata_retry_until(Instant::now() + Duration::from_secs(1))?
        else {
            self.reset_connection();
            return Err(InstrumentError::Disconnected);
        };
        self.metadata = Some(metadata.clone());
        self.raw.clear();
        self.pending.clear();
        self.decoder = Some(Decoder::new(metadata.calibration, self.voltage_mv));
        let mode_command = match self.mode {
            InstrumentMode::Source => Command::SourceMode,
            InstrumentMode::Ampere => Command::AmpereMode,
        };
        self.write_command(mode_command)?;
        self.write_command(Command::Start)?;
        Ok(())
    }
}

impl InstrumentDriver for Ppk2Driver {
    fn info(&self) -> &InstrumentInfo {
        &self.info
    }

    fn start(&mut self) -> InstrumentResult<()> {
        self.open_port()?;
        if self.metadata.is_some() {
            return Ok(());
        }
        // Safe state first: the output is switched off before anything else,
        // the stream is stopped, the voltage is reset and stale queued input is discarded.
        self.write_command(Command::Output(false))?;
        self.write_command(Command::Stop)?;
        self.write_command(Command::Voltage(800))?;
        self.drain_input();
        self.begin_measurement()
    }

    fn read(&mut self) -> InstrumentResult<SampleBlock> {
        if self.decoder.is_none() {
            return Err(InstrumentError::Disconnected);
        }
        if let Some(block) = self.emit_pending() {
            return Ok(block);
        }
        let mut buf = [0u8; 4096];
        match self.read_chunk(&mut buf) {
            Ok(0) => Ok(SampleBlock::Samples(Vec::new())),
            Ok(n) => {
                self.raw.extend_from_slice(&buf[..n]);
                self.decode_raw_samples();
                Ok(self
                    .emit_pending()
                    .unwrap_or_else(|| SampleBlock::Samples(Vec::new())))
            }
            Err(error) => {
                self.reset_connection();
                Err(error)
            }
        }
    }

    /// Leaves the device off at 800 mV. Measured after SIGKILL on the real PPK2: idle current
    /// was ~2.46 uA (output off, load not driven), and the next start resets to this safe state.
    fn reset_safe(&mut self) -> InstrumentResult<()> {
        self.write_command(Command::Stop)?;
        self.write_command(Command::Output(false))?;
        self.write_command(Command::Voltage(800))?;
        self.drain_input();
        Ok(())
    }

    fn set(&mut self, control: &str, value: ControlValue) -> InstrumentResult<Applied> {
        match control {
            "output" => {
                let ControlValue::Switch(on) = value else {
                    return Err(InstrumentError::Other(
                        "output expects a switch value".to_string(),
                    ));
                };
                self.write_command(Command::Output(on))?;
                Ok(Applied::Sent)
            }
            "voltage" => {
                let ControlValue::Number(mv) = value else {
                    return Err(InstrumentError::Other(
                        "voltage expects millivolts".to_string(),
                    ));
                };
                let mv = mv as u32;
                if !(800..=5000).contains(&mv) {
                    return Err(InstrumentError::Other(format!(
                        "voltage must be between 800 and 5000 mV (got {mv})"
                    )));
                }
                self.write_command(Command::Voltage(mv)).inspect_err(|_| {
                    self.reset_connection();
                })?;
                self.voltage_mv = mv;
                if let Some(decoder) = self.decoder.as_mut() {
                    decoder.set_voltage(mv);
                }
                self.confirm_voltage(mv)
            }
            other => Err(InstrumentError::Other(format!(
                "unknown PPK2 control {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_takes_the_first_port_of_the_only_device() {
        let port = |name: &str, serial: &str, interface| FoundPort {
            name: name.to_string(),
            serial: Some(serial.to_string()),
            interface,
        };
        let linux = vec![
            port("/dev/ttyACM3", "A", Some(3)),
            port("/dev/ttyACM10", "A", Some(1)),
        ];
        assert_eq!(choose_port(linux).unwrap(), "/dev/ttyACM10");
        let unnumbered = vec![
            port("/dev/ttyACM10", "A", None),
            port("/dev/ttyACM9", "A", None),
        ];
        assert_eq!(choose_port(unnumbered).unwrap(), "/dev/ttyACM9");
        let mac = vec![
            port("/dev/tty.usbmodem1", "A", Some(1)),
            port("/dev/cu.usbmodem3", "A", Some(3)),
            port("/dev/cu.usbmodem1", "A", Some(1)),
        ];
        assert_eq!(choose_port(mac).unwrap(), "/dev/cu.usbmodem1");
        let two = vec![
            port("/dev/ttyACM0", "A", Some(1)),
            port("/dev/ttyACM2", "B", Some(1)),
        ];
        let error = choose_port(two).unwrap_err();
        assert!(
            error.contains("/dev/ttyACM0") && error.contains("/dev/ttyACM2"),
            "{error}"
        );
        assert!(choose_port(Vec::new())
            .unwrap_err()
            .contains("no PPK2 found"));
    }
}
