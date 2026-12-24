//! Takes the frame bytes out of an SWO stream (contract section 2, Links).

/// Bytes a header-less run may hold. A real sync packet is 6 bytes and a timestamp at most 5, so the bound
/// is never met by a whole packet: it only limits how much of a stream whose terminator was lost the filter
/// swallows before it reads a header again.
const MAX_RUN: usize = 16;
/// Data bytes per packet size ID (the low two bits of a header).
const SIZE: [u8; 4] = [0, 1, 2, 4];
const OVERFLOW: u8 = 0x70;
const SYNC_END: u8 = 0x80;

/// The part of a packet the next byte belongs to.
#[derive(Debug, Default, Clone, Copy)]
enum State {
    /// The next byte is a packet header.
    #[default]
    Header,
    /// `left` data bytes of a 1, 2 or 4 byte packet; `keep` says they are frame bytes.
    Payload { keep: bool, left: u8 },
    /// Payload of a multi-byte timestamp or extension: bytes with bit 7 set, ended by one without it.
    Timestamp { left: usize },
    /// The run of a sync packet, ended by the first byte with bit 7 set.
    Run { left: usize },
}

/// Push filter: keeps the payload of ITM software packets of one stimulus port.
///
/// Every other packet is skipped whole: other ports, hardware sources, timestamps, extensions, sync and
/// overflow. An overflow is not a gap by itself: `seq` and the CRC of the frames decide that, so it is the
/// frame decoder that reports a loss. Bytes lost on the link make the filter read headers at the wrong
/// place; it is back on the packet boundaries as soon as the bytes line up again.
#[derive(Debug)]
pub struct SwoFilter {
    port: u8,
    state: State,
}

impl SwoFilter {
    pub fn new(port: u8) -> Self {
        Self {
            port,
            state: State::Header,
        }
    }

    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        for &b in bytes {
            // A run over its bound does not consume its byte: that byte is read again as a header, so a
            // stream of continuation bytes cannot hide the packets that follow it.
            loop {
                match self.state {
                    State::Header => {
                        self.state = self.after_header(b);
                        break;
                    }
                    State::Payload { keep, left } => {
                        if keep {
                            out.push(b);
                        }
                        self.state = if left == 1 {
                            State::Header
                        } else {
                            State::Payload {
                                keep,
                                left: left - 1,
                            }
                        };
                        break;
                    }
                    State::Timestamp { left } => {
                        if b & 0x80 == 0 {
                            self.state = State::Header; // the terminator of the timestamp
                            break;
                        }
                        if left == 0 {
                            self.state = State::Header;
                            continue;
                        }
                        self.state = State::Timestamp { left: left - 1 };
                        break;
                    }
                    State::Run { left } => {
                        if b & 0x80 != 0 {
                            self.state = State::Header; // the terminator of sync or extension
                            break;
                        }
                        if left == 0 {
                            self.state = State::Header;
                            continue;
                        }
                        self.state = State::Run { left: left - 1 };
                        break;
                    }
                }
            }
        }
    }

    /// The state after reading a header byte. A header of no data bytes ends its packet here.
    fn after_header(&self, b: u8) -> State {
        match b & 3 {
            // 1, 2 or 4 data bytes; bit 2 tells a software source from a hardware one.
            n @ 1..=3 => State::Payload {
                keep: b & 4 == 0 && b >> 3 == self.port,
                left: SIZE[n as usize],
            },
            _ if b == OVERFLOW || b == SYNC_END => State::Header,
            // Sync: its run of zero bytes ends with the first byte that has bit 7 set.
            0 if b == 0x00 => State::Run { left: MAX_RUN },
            // Multi-byte timestamps and extensions carry their length in the continuation bits of their payload.
            _ if b & 0x80 != 0 => State::Timestamp { left: MAX_RUN },
            // The packets of no data bytes: the one-byte local timestamps (0b0TS[2:0]0000, TS 1..6, so 0x10 to
            // 0x60) and the single-byte extensions (0x08, 0x0C). 0x00 is the sync, 0x70 the overflow.
            _ => State::Header,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(port: u8, bytes: &[u8]) -> Vec<u8> {
        let mut filter = SwoFilter::new(port);
        let mut out = Vec::new();
        filter.push(bytes, &mut out);
        out
    }

    /// The same bytes, pushed one at a time, are filtered the same way.
    fn kept_byte_by_byte(port: u8, bytes: &[u8]) -> Vec<u8> {
        let mut filter = SwoFilter::new(port);
        let mut out = Vec::new();
        for b in bytes {
            filter.push(&[*b], &mut out);
        }
        out
    }

    const FRAME: &[u8] = b"\x01\x02\x03\x04\x05\x06\x07\x08";

    fn join(parts: &[&[u8]]) -> Vec<u8> {
        parts.iter().flat_map(|p| p.iter().copied()).collect()
    }

    /// The 1, 2 and 4 byte packets of port 1 that carry exactly these frame bytes.
    fn packets(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in payload.chunks(4) {
            out.push(
                0x08 | match chunk.len() {
                    1 => 1,
                    2 => 2,
                    _ => 3,
                },
            );
            out.extend_from_slice(chunk);
        }
        out
    }

    /// The bytes an SWO source sends for these frame bytes: software packets of port 1 of 1, 2 or 4 bytes,
    /// their lengths wandering like those of a real device. With the stream it returns where every header is.
    fn wrap(payload: &[u8]) -> (Vec<u8>, Vec<usize>) {
        let mut rng = 0x2545_F491u32;
        let (mut out, mut headers) = (Vec::new(), Vec::new());
        let mut i = 0;
        while i < payload.len() {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let id = 1 + rng % 3;
            let n = (1usize << (id - 1)).min(payload.len() - i);
            headers.push(out.len());
            out.push(0x08 | id as u8);
            out.extend_from_slice(&payload[i..i + n]);
            i += n;
        }
        (out, headers)
    }

    /// Event-like bytes: no counting sequence, which a stream of packets parses in a rhythm of its own.
    fn events(bytes: usize) -> Vec<u8> {
        let mut rng = 0x9E37_79B9u32;
        (0..bytes)
            .map(|_| {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                (rng >> 11) as u8
            })
            .collect()
    }

    #[test]
    fn the_payloads_of_the_port_of_interest_are_kept() {
        let stream = join(&[&[0x09], b"A", &[0x0A], b"BC", &packets(FRAME)]);
        let whole = join(&[b"A", b"BC", FRAME]);
        assert_eq!(kept(1, &stream), whole);
        assert_eq!(kept_byte_by_byte(1, &stream), whole);
        let (stream, _) = wrap(FRAME);
        assert_eq!(kept(1, &stream), FRAME);
    }

    #[test]
    fn nothing_but_its_own_packets_reaches_the_decoder() {
        for noise in [
            &[0x01u8, 0x0B][..],                   // port 0, 1 byte
            &[0x02, 0x0B, 0x0B],                   // port 0, 2 bytes
            &[0x03, b'w', b'x', b'y', b'z'],       // port 0, 4 bytes
            &[0x05, 0x01],                         // port 0, hardware source
            &[0x0F, 0x0B, 0x0B, 0x0B, 0x0B],       // port 1, hardware source
            &[0x19, b'A'],                         // port 3, software source
            &[0x70],                               // overflow
            &[0x00, 0x00, 0x00, 0x00, 0x00, 0x80], // sync
            &[0x10],                               // local timestamp of one byte, TS 1
            &[0x20],                               // local timestamp of one byte, TS 2
            &[0x30],                               // local timestamp of one byte, TS 3
            &[0x40], // local timestamp of one byte, TS 4, its header is not a run of anything
            &[0x50], // local timestamp of one byte, TS 5
            &[0x60], // local timestamp of one byte, TS 6
            &[0x08], // extension with no payload
            &[0x88, 0x0B], // extension, its payload byte looks like the header of a 4-byte packet of port 1
            &[0xAC, 0x8B, 0x0B], // extension of a hardware source, 2 payload bytes
            &[0xC0, 0x8B, 0x0B], // local timestamp, 2 payload bytes
            &[0x94, 0x80, 0x80, 0x80, 0x00], // global timestamp, 4 payload bytes
            &[0x84, 0x8B, 0x0B], // a reserved protocol packet
            &[0x08, 0x20], // packets of no data bytes
        ] {
            let stream = join(&[noise, &packets(FRAME)]);
            assert_eq!(
                kept(1, &stream),
                FRAME,
                "noise {noise:02x?} leaked or ate the frame"
            );
            assert_eq!(
                kept_byte_by_byte(1, &stream),
                FRAME,
                "noise {noise:02x?} is not whole across chunks"
            );
        }
    }

    // A local timestamp of one byte (format 2, TS 1..6) is a whole packet: of whatever follows it, only the
    // packets of the port of interest reach the decoder.
    #[test]
    fn a_local_timestamp_of_one_byte_ends_with_its_header() {
        for ts in [0x10u8, 0x20, 0x30, 0x40, 0x50, 0x60] {
            let stream = join(&[
                &[ts, 0x09],
                b"A",
                &[ts, 0x0A],
                b"BC",
                &[ts],
                &packets(FRAME),
            ]);
            let whole = join(&[b"A", b"BC", FRAME]);
            assert_eq!(kept(1, &stream), whole, "{ts:02x} ate the packet after it");
            assert_eq!(
                kept_byte_by_byte(1, &stream),
                whole,
                "{ts:02x} is not whole across chunks"
            );
        }
    }

    #[test]
    fn another_port_is_left_out() {
        let stream = [0x19u8, b'X', 0x09, b'Y'];
        assert_eq!(kept(1, &stream), b"Y");
        assert_eq!(kept(3, &stream), b"X");
    }

    #[test]
    fn a_packet_split_across_chunks_is_still_one_packet() {
        let stream = join(&[&packets(FRAME), &[0x09], b"\x09"]);
        for chunks in [1, 2, 3, 4, 5, 7] {
            let mut filter = SwoFilter::new(1);
            let mut out = Vec::new();
            for chunk in stream.chunks(chunks) {
                filter.push(chunk, &mut out);
            }
            assert_eq!(out, join(&[FRAME, b"\x09"]), "{chunks}-byte chunks");
        }
    }

    // Bytes lost on the link make the filter read headers at the wrong place until the bytes line up again:
    // what arrived before the loss stays whole and so does the rest, the frame decoder counts the loss.
    #[test]
    fn it_finds_its_way_back_after_lost_bytes() {
        let payload = events(2000);
        let (stream, headers) = wrap(&payload);
        for lost in [1usize, 3, 8] {
            for k in [headers.len() / 4, headers.len() / 2] {
                let at = headers[k];
                let out = kept(1, &join(&[&stream[..at], &stream[at + lost..]]));
                assert!(
                    out.starts_with(&payload[..at - k]) && out.ends_with(&payload[payload.len() * 3 / 4 ..]),
                    "{lost} bytes lost at packet {k}: {} of {} bytes kept, its beginning or its tail is not whole",
                    out.len(),
                    payload.len()
                );
            }
        }
    }

    // A lost terminator must not turn the filter into a sink: its run stops at its bound and the packets
    // that follow are handed over, only the bytes the run swallowed are gone.
    #[test]
    fn a_run_over_its_bound_lets_the_packets_after_it_through() {
        let payload = events(600);
        let (stream, _) = wrap(&payload);
        for run in [vec![0x00u8; MAX_RUN * 4], vec![0xFF; MAX_RUN * 4]] {
            let out = kept(1, &join(&[&run, &stream]));
            assert!(
                out.ends_with(&payload[payload.len() / 2..]),
                "a run of {:02x} swallowed {} of {} bytes",
                run[0],
                payload.len().saturating_sub(out.len()),
                payload.len()
            );
        }
    }
}
