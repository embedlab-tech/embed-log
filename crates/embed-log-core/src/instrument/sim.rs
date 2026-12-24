//! The simulated instrument. Contract, section 7.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{
    Applied, Channel, ChannelKind, Control, ControlKind, ControlValue, Gap, GapReason,
    InstrumentDriver, InstrumentError, InstrumentInfo, InstrumentResult, Sample, SampleBlock,
};
use crate::config::policy::InstrumentMode;

#[derive(Debug, Clone, Deserialize)]
pub struct Pulses {
    #[serde(default)]
    pub every_ms: u64,
    #[serde(default)]
    pub length_ms: u64,
    #[serde(default)]
    pub amps: f64,
    #[serde(default)]
    pub input: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Fault {
    #[serde(default)]
    pub at_ms: u64,
    #[serde(default)]
    pub lose_samples: u64,
    #[serde(default)]
    pub disconnect_ms: u64,
}

fn default_rate() -> u32 {
    100_000
}

fn default_load_ohm() -> f64 {
    6700.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct Scenario {
    #[serde(default = "default_rate")]
    pub rate: u32,
    #[serde(default = "default_load_ohm")]
    pub load_ohm: f64,
    #[serde(default)]
    pub settle_ms: u64,
    #[serde(default)]
    pub pulses: Option<Pulses>,
    #[serde(default)]
    pub faults: Vec<Fault>,
    #[serde(default)]
    pub confirms: bool,
    #[serde(default)]
    pub sent: Option<String>,
}

pub struct SimDriver {
    info: InstrumentInfo,
    scenario: Scenario,
    sent_path: Option<PathBuf>,
    voltage_mv: u32,
    output: bool,
    recording_start: Option<Instant>,
    next_sample: u64,
    faults_done: Vec<bool>,
    disconnect_until_ms: Option<u64>,
    settling_until_ms: Option<u64>,
}

impl SimDriver {
    pub fn from_file(path: &Path, mode: InstrumentMode, voltage_mv: u32) -> InstrumentResult<Self> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            InstrumentError::Other(format!("read sim scenario {}: {error}", path.display()))
        })?;
        let scenario: Scenario = serde_json::from_str(&text)
            .map_err(|error| InstrumentError::Other(format!("parse sim scenario: {error}")))?;
        if scenario.rate == 0 || !scenario.load_ohm.is_finite() || scenario.load_ohm <= 0.0 {
            return Err(InstrumentError::Other(
                "sim scenario needs a positive rate and load_ohm".to_string(),
            ));
        }
        let sent_path = scenario.sent.as_ref().map(PathBuf::from);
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
            model: "PPK2 sim".to_string(),
            channels: vec![
                Channel {
                    id: "current".to_string(),
                    unit: Some("A".to_string()),
                    kind: ChannelKind::Analog,
                    rate: scenario.rate,
                },
                Channel {
                    id: "D0".to_string(),
                    unit: None,
                    kind: ChannelKind::Digital,
                    rate: scenario.rate,
                },
            ],
            controls,
        };
        let faults_done = vec![false; scenario.faults.len()];
        Ok(Self {
            info,
            scenario,
            sent_path,
            voltage_mv,
            output: false,
            recording_start: None,
            next_sample: 0,
            faults_done,
            disconnect_until_ms: None,
            settling_until_ms: None,
        })
    }

    fn elapsed_ms(&self) -> u64 {
        self.recording_start
            .map(|start| start.elapsed().as_millis() as u64)
            .unwrap_or(0)
    }

    fn index_at_ms(&self, ms: u64) -> u64 {
        ((ms as u128) * (self.scenario.rate as u128) / 1000) as u64
    }

    fn time_at_index(&self, index: u64) -> u64 {
        ((index as u128) * 1_000_000_000 / (self.scenario.rate as u128)) as u64
    }

    fn due_fault(&self) -> Option<usize> {
        let elapsed = self.elapsed_ms();
        self.scenario
            .faults
            .iter()
            .enumerate()
            .find(|(index, fault)| {
                let start = self.index_at_ms(fault.at_ms);
                !self.faults_done[*index] && start <= self.next_sample && elapsed >= fault.at_ms
            })
            .map(|(index, _)| index)
    }

    fn next_fault_start(&self) -> Option<u64> {
        self.scenario
            .faults
            .iter()
            .enumerate()
            .filter(|(index, fault)| {
                !self.faults_done[*index] && self.index_at_ms(fault.at_ms) >= self.next_sample
            })
            .map(|(_, fault)| self.index_at_ms(fault.at_ms))
            .min()
    }

    fn fault_block(&mut self, index: usize) -> SampleBlock {
        self.faults_done[index] = true;
        let fault = self.scenario.faults[index].clone();
        let start = self.index_at_ms(fault.at_ms);
        if fault.disconnect_ms > 0 {
            let end_ms = fault.at_ms.saturating_add(fault.disconnect_ms);
            let end = self.index_at_ms(end_ms);
            self.disconnect_until_ms = Some(end_ms);
            self.next_sample = end;
            SampleBlock::Gap(Gap {
                from: self.time_at_index(start),
                to: self.time_at_index(end),
                lost: Some(end.saturating_sub(start)),
                reason: GapReason::Disconnected,
            })
        } else {
            let end = start.saturating_add(fault.lose_samples);
            self.next_sample = end;
            SampleBlock::Gap(Gap {
                from: self.time_at_index(start),
                to: self.time_at_index(end),
                lost: Some(fault.lose_samples),
                reason: GapReason::Samples,
            })
        }
    }

    fn sample_at(&self, index: u64) -> Sample {
        let time_ms = (index * 1000) / self.scenario.rate as u64;
        let pulse = self.scenario.pulses.as_ref().filter(|pulses| {
            pulses.every_ms > 0
                && pulses.length_ms > 0
                && time_ms % pulses.every_ms < pulses.length_ms
        });
        let levels = pulse.map(|pulses| 1u8 << pulses.input.min(7)).unwrap_or(0);
        let amps = if !self.output || self.settling_until_ms.is_some_and(|until| time_ms < until) {
            0.0
        } else if let Some(pulses) = pulse {
            pulses.amps as f32
        } else {
            (self.voltage_mv as f64 / 1000.0 / self.scenario.load_ohm) as f32
        };
        Sample {
            amps: vec![amps],
            levels,
        }
    }

    fn record_sent(&self, control: &str, value: serde_json::Value) -> InstrumentResult<()> {
        let Some(path) = &self.sent_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut line = serde_json::to_string(&serde_json::json!({
            "control": control,
            "value": value
        }))
        .map_err(|error| InstrumentError::Other(format!("encode sim command: {error}")))?;
        line.push('\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| InstrumentError::Other(format!("open sim sent file: {error}")))?;
        file.write_all(line.as_bytes())
            .map_err(|error| InstrumentError::Other(format!("write sim sent file: {error}")))?;
        Ok(())
    }
}

impl InstrumentDriver for SimDriver {
    fn info(&self) -> &InstrumentInfo {
        &self.info
    }

    fn start(&mut self) -> InstrumentResult<()> {
        if self.recording_start.is_none() {
            self.recording_start = Some(Instant::now());
        }
        let elapsed = self.elapsed_ms();
        if let Some(until) = self.disconnect_until_ms {
            if elapsed < until {
                return Err(InstrumentError::Disconnected);
            }
            self.disconnect_until_ms = None;
        }
        Ok(())
    }

    fn read(&mut self) -> InstrumentResult<SampleBlock> {
        if self.recording_start.is_none() {
            return Err(InstrumentError::Disconnected);
        }
        if self
            .disconnect_until_ms
            .is_some_and(|until| self.elapsed_ms() < until)
        {
            return Err(InstrumentError::Disconnected);
        }
        if let Some(index) = self.due_fault() {
            return Ok(self.fault_block(index));
        }

        let rate = self.scenario.rate as u64;
        let chunk_ms = 10u64;
        let chunk_samples = (rate / 100).max(1);
        let next_ms = (self.next_sample as u128 * 1000 / rate as u128) as u64;
        let boundary_ms = next_ms.saturating_add(chunk_ms);
        let elapsed = self.elapsed_ms();
        if elapsed < boundary_ms {
            std::thread::sleep(Duration::from_millis(boundary_ms - elapsed));
        }

        let elapsed = self.elapsed_ms();
        let target = ((elapsed as u128) * (rate as u128) / 1000) as u64;
        let mut end = self.next_sample.saturating_add(chunk_samples).min(target);
        if let Some(fault_start) = self.next_fault_start() {
            if fault_start < end {
                end = fault_start;
            }
        }
        if end > self.next_sample {
            let samples = (self.next_sample..end)
                .map(|index| self.sample_at(index))
                .collect();
            self.next_sample = end;
            return Ok(SampleBlock::Samples(samples));
        }
        if let Some(index) = self.due_fault() {
            return Ok(self.fault_block(index));
        }
        Ok(SampleBlock::Samples(Vec::new()))
    }

    fn set(&mut self, control: &str, value: ControlValue) -> InstrumentResult<Applied> {
        match control {
            "output" => {
                let ControlValue::Switch(on) = value else {
                    return Err(InstrumentError::Other(
                        "output expects a switch value".to_string(),
                    ));
                };
                self.output = on;
                if on {
                    self.settling_until_ms =
                        Some(self.elapsed_ms().saturating_add(self.scenario.settle_ms));
                } else {
                    self.settling_until_ms = None;
                }
                self.record_sent("output", value.as_json())?;
            }
            "voltage" => {
                let ControlValue::Number(mv) = value else {
                    return Err(InstrumentError::Other(
                        "voltage expects millivolts".to_string(),
                    ));
                };
                if !(800..=5000).contains(&mv) {
                    return Err(InstrumentError::Other(format!(
                        "voltage must be between 800 and 5000 mV (got {mv})"
                    )));
                }
                self.voltage_mv = mv as u32;
                if self.scenario.settle_ms > 0 {
                    self.settling_until_ms =
                        Some(self.elapsed_ms().saturating_add(self.scenario.settle_ms));
                }
                self.record_sent("voltage", value.as_json())?;
            }
            other => {
                return Err(InstrumentError::Other(format!(
                    "unknown sim control {other:?}"
                )));
            }
        }
        Ok(if self.scenario.confirms {
            Applied::Confirmed
        } else {
            Applied::Sent
        })
    }
}
