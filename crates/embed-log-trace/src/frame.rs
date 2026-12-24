//! Frames on a serial link (contract section 2).

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Info {
    pub version: u8,
    pub flags: u8,
    pub boot_id: u32,
    pub trace_ns: u64,
    pub uptime_ticks: u64,
    pub ticks_per_sec: u32,
    pub metadata: [u8; 8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// Frames are missing or damaged; how many events they held is unknown.
    Link,
    /// The device dropped events and counted them.
    Device,
}

/// Events are missing at this place of the event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Gap {
    /// Number of event bytes delivered before the gap.
    pub offset: u64,
    pub reason: GapReason,
    /// Events lost, when the device counted them.
    pub events: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// Whole events, without the frame.
    Events(Vec<u8>),
    Text(Vec<u8>),
    Info(Info),
    Gap(Gap),
    /// The device restarted: its clock and its drop counter start again.
    Boot {
        offset: u64,
        boot_id: u32,
    },
}

/// Payload plus `type u8, seq u16, dropped u32` and `crc16`: at most 1024 bytes before COBS, so at most
/// 1029 encoded. Anything longer between two zeros is noise, not a frame.
const MAX_ENCODED: usize = 1029;
const MIN_RAW: usize = 9;
const MAX_RAW: usize = 1024;
const HEADER: usize = 7;
const INFO_LEN: usize = 34;
const TRACE: u8 = 1;
const TEXT: u8 = 2;
const INFO: u8 = 3;

/// CRC-16/CCITT-FALSE: polynomial 0x1021, initial 0xFFFF, no reflection, no final xor.
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// COBS decode of one chunk between zeros. The zero that terminated the frame was already consumed by the
/// splitter, so a group ending at the end of the chunk has no implied zero after it.
fn cobs_decode(chunk: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(chunk.len());
    let mut i = 0;
    while i < chunk.len() {
        let code = chunk[i];
        if code == 0 {
            return None;
        }
        let end = i + code as usize; // one past the last data byte of this group
        if end > chunk.len() {
            return None;
        }
        let group = &chunk[i + 1..end];
        if group.contains(&0) {
            return None;
        }
        out.extend_from_slice(group);
        i = end;
        if i < chunk.len() && code < 0xFF {
            out.push(0);
        }
    }
    Some(out)
}

fn parse_info(p: &[u8]) -> Info {
    Info {
        version: p[0],
        flags: p[1],
        boot_id: u32::from_le_bytes(p[2..6].try_into().unwrap()),
        trace_ns: u64::from_le_bytes(p[6..14].try_into().unwrap()),
        uptime_ticks: u64::from_le_bytes(p[14..22].try_into().unwrap()),
        ticks_per_sec: u32::from_le_bytes(p[22..26].try_into().unwrap()),
        metadata: p[26..34].try_into().unwrap(),
    }
}

/// Push decoder: feed it chunks of any size.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    /// Encoded bytes since the last zero.
    partial: Vec<u8>,
    /// The current chunk already exceeds any frame: drop bytes until the next zero.
    overflow: bool,
    /// `seq` of the last frame accepted in this boot segment; none before the first frame.
    last_seq: Option<u16>,
    /// `dropped` of the last accepted frame; a counter that falls has restarted, so counting starts at 0.
    last_dropped: u32,
    boot_id: Option<u32>,
    /// Event bytes delivered so far: where the next event, or a gap, begins.
    event_offset: u64,
    /// A frame was accepted: from here a damaged chunk is a lost frame, not noise before the stream.
    accepted_any: bool,
    /// A damaged chunk reported its loss already: the missing `seq` it causes must not report it again.
    pending_damage: bool,
    /// A frame since the last INFO numbered backwards (or repeated), so a new boot's frames arrived before
    /// that boot's INFO.
    seq_restarted: bool,
    /// The old boot's `dropped` already counted before a suspected restart; a late INFO of the new boot
    /// counts it again as the new boot's drops.
    saved_dropped: Option<u32>,
    /// A Link gap was reported since the last INFO.
    link_since_info: bool,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Item>) {
        for &b in bytes {
            if b == 0 {
                self.finish_chunk(out);
                self.partial.clear();
                self.overflow = false;
            } else if self.overflow {
                // still noise
            } else if self.partial.len() == MAX_ENCODED {
                self.overflow = true;
                self.partial.clear();
                // A chunk longer than any frame can never be the frame it held: its loss is known now.
                self.damaged(out);
            } else {
                self.partial.push(b);
            }
        }
    }

    fn finish_chunk(&mut self, out: &mut Vec<Item>) {
        if self.overflow || self.partial.is_empty() {
            return;
        }
        let Some(raw) = cobs_decode(&self.partial) else {
            self.damaged(out);
            return;
        };
        if raw.len() < MIN_RAW || raw.len() > MAX_RAW {
            self.damaged(out);
            return;
        }
        let (body, crc) = raw.split_at(raw.len() - 2);
        if crc16(body) != u16::from_le_bytes([crc[0], crc[1]]) {
            self.damaged(out);
            return;
        }
        let kind = body[0];
        let seq = u16::from_le_bytes([body[1], body[2]]);
        let dropped = u32::from_le_bytes(body[3..7].try_into().unwrap());
        let payload = &body[HEADER..];
        if kind == INFO && payload.len() != INFO_LEN {
            self.damaged(out);
            return;
        }
        self.accepted_any = true;
        let mut restart = false;
        let mut late = false;
        let mut saved_restart_dropped = None;

        if kind == INFO {
            let boot_id = u32::from_le_bytes(payload[2..6].try_into().unwrap());
            if self.boot_id != Some(boot_id) {
                restart = self.boot_id.is_some();
                // `seq` counts the frames of a boot, so the INFO that opens a boot is that boot's first
                // frame and carries 0. A new boot's INFO with any other `seq` arrived late, its boot's
                // first INFO lost: its `seq` and `dropped` continue the accepted frames only when they
                // are already that boot's - the INFO follows them, or the numbering restarted since the
                // old boot's last INFO and this INFO is ahead of the accepted frames. Otherwise the
                // accepted frames still belong to the old boot: start the drop count at 0 and keep
                // `last_seq` so the missing seq is reported as a link gap.
                late = restart
                    && seq != 0
                    && matches!(
                        self.last_seq,
                        Some(last) if seq == last.wrapping_add(1) || (self.seq_restarted && seq > last)
                    );
                out.push(Item::Boot {
                    offset: self.event_offset,
                    boot_id,
                });
                self.boot_id = Some(boot_id);
                if restart && !late {
                    if seq == 0 {
                        // The device started again: its seq begins at this INFO and its drop counter began at 0.
                        self.last_seq = None;
                        self.pending_damage = false;
                    }
                    self.last_dropped = 0;
                }
                // A first or late INFO is a frame like any other: the checks below still apply to it.
            }
            if let Some(saved) = self.saved_dropped.take() {
                if restart && late && saved > 0 {
                    saved_restart_dropped = Some(saved);
                }
            }
        }

        let missing = matches!(self.last_seq, Some(last) if seq != last.wrapping_add(1));
        if let Some(last) = self.last_seq {
            if seq == last || (seq < last && seq.wrapping_sub(last) > 0x100) {
                if kind != INFO && !self.seq_restarted {
                    // The first backwards `seq` since the last INFO may be a new boot whose INFO was
                    // lost. Its drops counted from 0, not from the old boot's: remember the old count
                    // so the late INFO reports it as the new boot's drops.
                    self.saved_dropped = Some(if dropped < self.last_dropped {
                        0
                    } else {
                        self.last_dropped
                    });
                }
                self.seq_restarted = true;
            }
        }
        self.last_seq = Some(seq);
        if kind == INFO {
            self.seq_restarted = false;
        }
        if dropped < self.last_dropped {
            // A device whose counter falls restarted without its INFO reaching us: its new counter
            // counted from 0, so the events it already reports were lost in the new boot and must be.
            self.last_dropped = 0;
        }
        let rise = dropped > self.last_dropped;
        let lost = dropped - self.last_dropped;
        self.last_dropped = dropped;
        // Frames lost on the link and events dropped on the device are separate losses: report each once.
        if missing && !self.pending_damage {
            out.push(Item::Gap(Gap {
                offset: self.event_offset,
                reason: GapReason::Link,
                events: None,
            }));
            self.link_since_info = true;
        }
        // A new boot's INFO with seq != 0 means the frame that opened that boot was lost. Report it unless
        // a Link gap since the previous INFO already covered the loss.
        if kind == INFO && restart && seq != 0 && !self.link_since_info {
            out.push(Item::Gap(Gap {
                offset: self.event_offset,
                reason: GapReason::Link,
                events: None,
            }));
            self.link_since_info = true;
        }
        if let Some(saved) = saved_restart_dropped {
            out.push(Item::Gap(Gap {
                offset: self.event_offset,
                reason: GapReason::Device,
                events: Some(saved),
            }));
        }
        if rise {
            out.push(Item::Gap(Gap {
                offset: self.event_offset,
                reason: GapReason::Device,
                events: Some(lost),
            }));
        }
        self.pending_damage = false;
        if kind == INFO {
            self.link_since_info = false;
        }

        match kind {
            TRACE => {
                self.event_offset += payload.len() as u64;
                out.push(Item::Events(payload.to_vec()));
            }
            TEXT => out.push(Item::Text(payload.to_vec())),
            INFO => out.push(Item::Info(parse_info(payload))),
            _ => {}
        }
    }

    /// The chunk between two zeros is not a decodable frame: the frame it should have been is lost.
    /// Before the first accepted frame the stream has not started, so noise there is no loss.
    fn damaged(&mut self, out: &mut Vec<Item>) {
        // Corruption that puts a 0x00 inside a frame splits it into several bad chunks: the frame it
        // held is one loss and is reported once, until the next frame is accepted.
        if !self.accepted_any || self.pending_damage {
            return;
        }
        out.push(Item::Gap(Gap {
            offset: self.event_offset,
            reason: GapReason::Link,
            events: None,
        }));
        self.pending_damage = true;
        self.link_since_info = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cobs_encode(data: &[u8]) -> Vec<u8> {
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

    fn frame(kind: u8, seq: u16, dropped: u32, payload: &[u8]) -> Vec<u8> {
        let mut raw = vec![kind];
        raw.extend_from_slice(&seq.to_le_bytes());
        raw.extend_from_slice(&dropped.to_le_bytes());
        raw.extend_from_slice(payload);
        let crc = crc16(&raw);
        raw.extend_from_slice(&crc.to_le_bytes());
        let mut enc = cobs_encode(&raw);
        enc.push(0);
        enc
    }

    fn info(seq: u16, dropped: u32, boot: u32) -> Vec<u8> {
        let mut p = vec![1, 0];
        p.extend_from_slice(&boot.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());
        p.extend_from_slice(&10_000u32.to_le_bytes());
        p.extend_from_slice(&[7u8; 8]);
        frame(INFO, seq, dropped, &p)
    }

    fn trace(seq: u16, dropped: u32, payload: &[u8]) -> Vec<u8> {
        frame(TRACE, seq, dropped, payload)
    }

    fn damage(bytes: &[u8]) -> Vec<u8> {
        let mut v = bytes.to_vec();
        let at = v.len() / 2;
        v[at] ^= if v[at] ^ 1 != 0 { 1 } else { 2 }; // never 0, so the chunk does not split
        v
    }

    fn run(stream: &[u8]) -> Vec<Item> {
        let mut decoder = FrameDecoder::new();
        let mut out = Vec::new();
        decoder.push(stream, &mut out);
        out
    }

    fn gaps(items: &[Item]) -> Vec<Gap> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Gap(g) => Some(*g),
                _ => None,
            })
            .collect()
    }

    fn events(items: &[Item]) -> Vec<u8> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Events(e) => Some(e.as_slice()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect()
    }

    fn boot(items: &[Item]) -> Vec<(u32, u64)> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Boot { offset, boot_id } => Some((*boot_id, *offset)),
                _ => None,
            })
            .collect()
    }

    // Finding 1: the INFO of boot 2 is lost and a TRACE arrives with a lower `dropped` than boot 1 reached.
    #[test]
    fn a_restarted_drop_counter_counts_from_its_new_start() {
        let stream = [
            info(0, 0, 1),
            trace(1, 9, b"AA"),
            trace(2, 9, b"BB"),
            trace(3, 0, b"CC"), // boot 2, its INFO lost: the counter restarted below 9
            trace(4, 4, b"DD"),
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABBCCDD");
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 0,
                    reason: GapReason::Device,
                    events: Some(9)
                },
                Gap {
                    offset: 6,
                    reason: GapReason::Device,
                    events: Some(4)
                }
            ]
        );
    }

    // Finding 2: joining before the first INFO must not skip the seq and dropped checks.
    #[test]
    fn a_first_info_after_frames_still_reports_the_loss() {
        let stream = [trace(10, 0, b"AA"), info(13, 4, 7)].concat();
        let items = run(&stream);
        assert_eq!(boot(&items), [(7, 2)]);
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(4)
                }
            ]
        );
    }

    // Finding 2: on a restart a non-zero `dropped` is a Device gap, from INFO or TRACE alike.
    #[test]
    fn a_restart_reports_the_drops_of_its_first_frames() {
        let items = run(&[info(0, 0, 1), trace(1, 0, b"AA"), info(2, 3, 2)].concat());
        assert_eq!(boot(&items), [(1, 0), (2, 2)]);
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(3)
                }
            ]
        );
        // A first frame of a fresh stream reports the same way, INFO or TRACE.
        for first in [info(0, 5, 1), trace(0, 5, b"")] {
            let items = run(&first);
            assert_eq!(
                gaps(&items),
                [Gap {
                    offset: 0,
                    reason: GapReason::Device,
                    events: Some(5)
                }]
            );
        }
    }

    // Finding 3: a damaged frame reports its gap even when no later frame of its boot shows the missing seq.
    #[test]
    fn a_damaged_frame_reports_its_gap_once() {
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            damage(&trace(2, 0, b"BB")), // last frame before the restart
            info(0, 0, 2),
            trace(1, 0, b"CC"),
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AACC");
        assert_eq!(
            gaps(&items),
            [Gap {
                offset: 2,
                reason: GapReason::Link,
                events: None
            }]
        );
    }

    // The missing seq the damaged frame causes must not report the same loss a second time.
    #[test]
    fn a_damaged_frame_and_its_missing_seq_make_one_gap() {
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            damage(&trace(2, 0, b"BB")),
            trace(3, 0, b"CC"),
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AACC");
        assert_eq!(
            gaps(&items),
            [Gap {
                offset: 2,
                reason: GapReason::Link,
                events: None
            }]
        );
    }

    #[test]
    fn a_damaged_last_frame_of_the_capture_reports_its_gap() {
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            damage(&trace(2, 0, b"BB")),
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AA");
        assert_eq!(
            gaps(&items),
            [Gap {
                offset: 2,
                reason: GapReason::Link,
                events: None
            }]
        );
    }

    // Finding 4: a missing seq and a rise of `dropped` are two losses, reported as two gaps.
    #[test]
    fn link_and_device_loss_at_the_same_place_are_two_gaps() {
        let stream = [info(0, 0, 1), trace(1, 0, b"AA"), trace(4, 5, b"BB")].concat();
        let items = run(&stream);
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(5)
                }
            ]
        );
    }

    // One corrupted byte turned into 0x00 splits the frame into two bad chunks: still one loss, one gap.
    #[test]
    fn a_zero_inside_a_frame_is_one_gap() {
        let mut broken = trace(2, 0, b"BB");
        let at = broken.len() / 2;
        broken[at] = 0;
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            broken,
            trace(3, 0, b"CC"),
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AACC");
        assert_eq!(
            gaps(&items),
            [Gap {
                offset: 2,
                reason: GapReason::Link,
                events: None
            }]
        );
    }

    // The INFO of boot 2 is lost and its TRACE arrives first; the late INFO must not count its drops again.
    #[test]
    fn a_late_info_continues_the_drops_of_the_frames_it_rejoins() {
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            trace(1, 5, b"BB"), // boot 2, its INFO lost
            info(2, 5, 2),      // the late INFO of boot 2, same seq and dropped as the TRACE above
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(boot(&items), [(1, 0), (2, 4)]);
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                }, // the lost INFO of boot 2
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(5)
                }
            ]
        );
    }

    // A frame lost between the TRACE and the late INFO of that boot is not hidden by the INFO's restart.
    #[test]
    fn a_frame_lost_before_a_late_info_is_reported() {
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            trace(1, 5, b"BB"), // boot 2, its INFO lost
            trace(3, 5, b"CC"), // seq 2 was lost
            info(4, 5, 2),      // the late INFO of boot 2, continuing the seq of the TRACE above
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABBCC");
        assert_eq!(boot(&items), [(1, 0), (2, 6)]);
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                }, // the lost INFO of boot 2
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(5)
                },
                Gap {
                    offset: 4,
                    reason: GapReason::Link,
                    events: None
                } // the lost TRACE with seq 2
            ]
        );
    }

    // Finding 1: a new boot's INFO arrives after only old-boot frames. Its drops are new, not already
    // counted, so the drop count restarts at 0 and the missing seq still produces a Link gap.
    #[test]
    fn a_new_boot_info_after_only_old_frames_reports_its_drops() {
        let stream = [info(0, 0, 1), trace(1, 5, b"AA"), info(7, 5, 2)].concat();
        let items = run(&stream);
        assert_eq!(boot(&items), [(1, 0), (2, 2)]);
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 0,
                    reason: GapReason::Device,
                    events: Some(5)
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(5)
                }
            ]
        );
    }

    // Finding 1: the old boot's last seq is high (40000), so boot 2's seq 1 is a numeric fall, not a
    // forward wrap and not an old-boot frame. The late INFO must not report its drops a second time.
    #[test]
    fn a_restart_from_a_high_old_seq_does_not_double_count_drops() {
        let stream = [
            info(39999, 0, 1),
            trace(40000, 0, b"AA"),
            trace(1, 5, b"BB"), // boot 2, its INFO lost
            info(3, 5, 2),      // late INFO of boot 2, next seq 2 was lost
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABB");
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(5)
                },
                Gap {
                    offset: 4,
                    reason: GapReason::Link,
                    events: None
                }
            ]
        );
    }

    // Finding 2: boot 2's INFO and first frame are lost, yet its frame numbers line up after boot 1's,
    // so only the restart INFO's non-zero seq reveals the loss.
    #[test]
    fn a_restart_info_with_nonzero_seq_reports_the_lost_opening_frame() {
        let stream = [
            info(0, 0, 1),
            trace(1, 0, b"AA"),
            trace(2, 0, b"BB"),
            info(3, 0, 2),
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABB");
        assert_eq!(
            gaps(&items),
            [Gap {
                offset: 4,
                reason: GapReason::Link,
                events: None
            }]
        );
    }

    // Finding 2: a falling drop counter re-baselines at 0 even when the old count was not 0.
    #[test]
    fn a_falling_drop_counter_reports_its_new_start() {
        let stream = [info(0, 0, 1), trace(1, 9, b"AA"), trace(2, 3, b"BB")].concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABB");
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 0,
                    reason: GapReason::Device,
                    events: Some(9)
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(3)
                }
            ]
        );
    }

    // Finding 1: boot 2's INFO is lost and its first TRACE has a dropped count above boot 1's last
    // count. That TRACE's drops and the old boot's count together are boot 2's total, reported once.
    #[test]
    fn a_late_info_restarts_drops_above_the_old_count() {
        let stream = [
            info(0, 0, 1),
            trace(1, 5, b"AA"),
            trace(1, 8, b"BB"), // boot 2, its INFO lost
            info(2, 8, 2),      // late INFO of boot 2
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABB");
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 0,
                    reason: GapReason::Device,
                    events: Some(5)
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Device,
                    events: Some(3)
                },
                Gap {
                    offset: 4,
                    reason: GapReason::Device,
                    events: Some(5)
                }
            ]
        );
    }

    // Finding 1: same as above with the new boot's drops equal to boot 1's last count (no rise to hide
    // them): the late INFO still reports boot 2's drops once.
    #[test]
    fn a_late_info_restarts_drops_unchanged_from_the_old_count() {
        let stream = [
            info(0, 0, 1),
            trace(1, 5, b"AA"),
            trace(1, 5, b"BB"), // boot 2, its INFO lost
            info(2, 5, 2),      // late INFO of boot 2
        ]
        .concat();
        let items = run(&stream);
        assert_eq!(events(&items), b"AABB");
        assert_eq!(
            gaps(&items),
            [
                Gap {
                    offset: 0,
                    reason: GapReason::Device,
                    events: Some(5)
                },
                Gap {
                    offset: 2,
                    reason: GapReason::Link,
                    events: None
                },
                Gap {
                    offset: 4,
                    reason: GapReason::Device,
                    events: Some(5)
                }
            ]
        );
    }
}
