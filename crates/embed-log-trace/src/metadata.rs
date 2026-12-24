//! TSDL metadata to event layouts, and bytes to events (contract section 1).

use std::collections::HashMap;

use serde::Serialize;

#[derive(Debug, thiserror::Error)]
#[error("metadata line {line}: {reason}")]
pub struct MetadataError {
    pub line: usize,
    pub reason: String,
}

/// Decoding stopped at `offset`, the first byte that belongs to no complete, known event.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("byte {offset}: {reason}")]
pub struct DecodeError {
    pub offset: usize,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Value<'a> {
    Unsigned(u64),
    Signed(i64),
    Text(&'a str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event<'a> {
    pub offset: usize,
    pub timestamp_ns: u64,
    pub id: u16,
    pub name: &'a str,
    pub fields: Vec<(&'a str, Value<'a>)>,
}

/// A field's type: fixed size, little-endian, or a zero-filled fixed-length string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    U8,
    U16,
    U32,
    U64,
    I8,
    I32,
    Str(u64),
}

impl Kind {
    fn size(self) -> u64 {
        match self {
            Kind::U8 | Kind::I8 => 1,
            Kind::U16 => 2,
            Kind::U32 | Kind::I32 => 4,
            Kind::U64 => 8,
            Kind::Str(n) => n,
        }
    }
}

#[derive(Debug, Clone)]
struct Layout {
    name: String,
    fields: Vec<(String, Kind)>,
    size: u64,
}

/// The event layouts of one firmware build.
#[derive(Debug, Clone)]
pub struct Metadata {
    /// (stream_id, id) of the events, as declared in the metadata.
    layouts: HashMap<(u64, u64), Layout>,
    /// True when `packet.header` / `packet.context` declare a packet header.
    framed: bool,
    /// Byte size of the packet header, meaningful when `framed`.
    packet_header: u64,
    /// Offset of `stream_id` inside the packet header, when it has one.
    stream_id_at: Option<u64>,
}

impl Metadata {
    pub fn parse(text: &str) -> Result<Self, MetadataError> {
        Parser::new(text).run()
    }

    /// Events in order. The iterator ends after the first error.
    pub fn events<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> impl Iterator<Item = Result<Event<'a>, DecodeError>> + 'a {
        Decoder {
            md: self,
            bytes,
            pos: 0,
            done: false,
            in_packet: false,
            packet_start: 0,
            event_off: 0,
            packet_end: 0,
            stream: 0,
        }
    }

    /// How many leading bytes form whole events, judged only from the sizes in the metadata and
    /// without reading any field. A trailing part of an event or packet is not counted.
    pub fn whole_events(&self, bytes: &[u8]) -> usize {
        let mut pos = 0usize;
        while pos < bytes.len() {
            if !self.framed {
                if bytes.len().saturating_sub(pos) < 10 {
                    return pos;
                }
                let Some(id) = u16_at(bytes, pos + 8) else {
                    return pos;
                };
                let Some(layout) = self.layouts.get(&(0, u64::from(id))) else {
                    return pos;
                };
                let total = match 10u64
                    .checked_add(layout.size)
                    .and_then(|t| usize::try_from(t).ok())
                {
                    Some(total) => total,
                    None => return pos,
                };
                let next = match pos.checked_add(total) {
                    Some(next) if next <= bytes.len() => next,
                    _ => return pos,
                };
                pos = next;
                continue;
            }
            let (Some(raw_stream), Some(bits)) =
                (u16_at(bytes, pos), u16_at(bytes, pos.saturating_add(2)))
            else {
                return pos;
            };
            if bits % 8 != 0 || u64::from(bits) / 8 < self.packet_header {
                return pos;
            }
            let size = usize::from(bits) / 8;
            let Some(end) = pos.checked_add(size).filter(|&end| end <= bytes.len()) else {
                return pos;
            };
            let header = match usize::try_from(self.packet_header) {
                Ok(header) => header,
                Err(_) => return pos,
            };
            let stream = match self.stream_id_at {
                Some(at) => match usize::try_from(at)
                    .ok()
                    .and_then(|at| u16_at(bytes, pos.saturating_add(at)))
                {
                    Some(raw) => u64::from(raw),
                    _ => return pos,
                },
                None => u64::from(raw_stream),
            };
            let Some(mut off) = pos.checked_add(header) else {
                return pos;
            };
            if off > end {
                return pos;
            }
            while off < end {
                if off
                    .checked_add(10)
                    .map_or(true, |header_end| header_end > end)
                {
                    return pos;
                }
                let Some(id) = u16_at(bytes, off + 8) else {
                    return pos;
                };
                let Some(layout) = self.layouts.get(&(stream, u64::from(id))) else {
                    return pos;
                };
                let total = match 10u64
                    .checked_add(layout.size)
                    .and_then(|t| usize::try_from(t).ok())
                {
                    Some(total) => total,
                    None => return pos,
                };
                let next = match off.checked_add(total) {
                    Some(next) if next <= end => next,
                    _ => return pos,
                };
                off = next;
            }
            pos = end;
        }
        pos
    }
}

// ---------------------------------------------------------------- parsing --

fn is_word(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

fn is_ws(b: u8) -> bool {
    b.is_ascii_whitespace()
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(|&c| is_ws(c)) {
        i += 1;
    }
    i
}

/// Byte after the identifiers `[A-Za-z0-9_]+`, or `None` if it is empty.
fn scan_ident(b: &[u8], i: usize) -> Option<usize> {
    let mut k = i;
    while b.get(k).is_some_and(|&c| is_word(c)) {
        k += 1;
    }
    (k > i).then_some(k)
}

/// `= <number> ;`, the number hex or decimal, saturating. Returns the byte after `;`.
fn scan_number(b: &[u8], i: usize) -> Option<(u64, usize)> {
    let mut k = skip_ws(b, i);
    if b.get(k) != Some(&b'=') {
        return None;
    }
    k = skip_ws(b, k + 1);
    let hex = b.get(k) == Some(&b'0') && matches!(b.get(k + 1), Some(b'x') | Some(b'X'));
    let digits = if hex { k + 2 } else { k };
    let mut end = digits;
    while b.get(end).is_some_and(|&c| {
        if hex {
            c.is_ascii_hexdigit()
        } else {
            c.is_ascii_digit()
        }
    }) {
        end += 1;
    }
    if end == digits {
        return None;
    }
    let text = std::str::from_utf8(&b[digits..end]).ok()?;
    let value = u64::from_str_radix(text, if hex { 16 } else { 10 }).unwrap_or(u64::MAX);
    let k = skip_ws(b, end);
    (b.get(k) == Some(&b';')).then_some((value, k + 1))
}

/// All field declarations of a struct body, unknown types skipped as the Zephyr viewer does.
fn parse_fields(b: &[u8]) -> Vec<(String, Kind)> {
    let mut fields = Vec::new();
    for decl in b.split(|&c| c == b';') {
        if let Some((name, kind)) = parse_field_decl(decl) {
            fields.push((name, kind));
        }
    }
    fields
}

/// One `type name[N]` declaration; `None` unless it is exactly that shape.
fn parse_field_decl(decl: &[u8]) -> Option<(String, Kind)> {
    let mut i = skip_ws(decl, 0);
    let type_end = scan_ident(decl, i)?;
    let ty = &decl[i..type_end];
    i = skip_ws(decl, type_end);
    let name_end = scan_ident(decl, i)?;
    let name = std::str::from_utf8(&decl[i..name_end]).ok()?.to_owned();
    i = skip_ws(decl, name_end);
    let mut len = 1u64;
    if decl.get(i) == Some(&b'[') {
        let start = i + 1;
        let mut end = start;
        while decl.get(end).is_some_and(|&c| c.is_ascii_digit()) {
            end += 1;
        }
        if end == start || decl.get(end) != Some(&b']') {
            return None;
        }
        let digits = std::str::from_utf8(&decl[start..end]).ok()?;
        len = digits.parse::<u64>().unwrap_or(u64::MAX);
        i = skip_ws(decl, end + 1);
    }
    if i != decl.len() {
        return None;
    }
    let kind = if ty == b"ctf_bounded_string_t" {
        Kind::Str(len)
    } else if ty == b"uint8_t" {
        Kind::U8
    } else if ty == b"uint16_t" {
        Kind::U16
    } else if ty == b"uint32_t" {
        Kind::U32
    } else if ty == b"uint64_t" {
        Kind::U64
    } else if ty == b"int8_t" {
        Kind::I8
    } else if ty == b"int32_t" {
        Kind::I32
    } else {
        return None; // unknown type: skipped, as the Zephyr viewer does
    };
    Some((name, kind))
}

struct Parser<'a> {
    b: &'a [u8],
    layouts: HashMap<(u64, u64), Layout>,
    framed: bool,
    packet_fields: Vec<(String, Option<u64>)>, // name, byte size (None: unknown type)
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser {
            b: text.as_bytes(),
            layouts: HashMap::new(),
            framed: false,
            packet_fields: Vec::new(),
        }
    }

    fn err(&self, at: usize, reason: &str) -> MetadataError {
        let line = self.b[..at.min(self.b.len())]
            .iter()
            .filter(|&&c| c == b'\n')
            .count()
            + 1;
        MetadataError {
            line,
            reason: reason.to_owned(),
        }
    }

    fn run(mut self) -> Result<Metadata, MetadataError> {
        self.events()?;
        self.packet()?;
        if self.layouts.is_empty() {
            return Err(self.err(0, "metadata declares no events"));
        }
        let mut packet_header = 0u64;
        let mut stream_id_at = None;
        if self.framed {
            for (name, size) in &self.packet_fields {
                let size = match size {
                    Some(size) => *size,
                    None => return Err(self.err(0, "unsupported packet field type")),
                };
                if name == "stream_id" && stream_id_at.is_none() {
                    stream_id_at = Some(packet_header);
                }
                packet_header = packet_header.saturating_add(size);
            }
            if packet_header < 4 {
                return Err(self.err(0, "packet header too small"));
            }
        }
        Ok(Metadata {
            layouts: self.layouts,
            framed: self.framed,
            packet_header,
            stream_id_at,
        })
    }

    /// Every `event { ... };` block, brace-balanced like Zephyr's viewer.
    ///
    /// Parsed blocks never overlap: scanning resumes after the block just parsed, so a nested or
    /// repeated opener cannot make the same bytes be parsed again (quadratic time and memory).
    fn events(&mut self) -> Result<(), MetadataError> {
        let mut search = 0;
        while let Some(p) = find(self.b, search, b"event") {
            if p > 0 && is_word(self.b[p - 1]) {
                search = p + 1;
                continue;
            }
            let open = skip_ws(self.b, p + 5);
            if self.b.get(open) != Some(&b'{') {
                search = p + 1;
                continue;
            }
            let start = open + 1;
            let end = match self.close(start) {
                Some(end) => end,
                None => return Err(self.err(start, "unterminated event block")),
            };
            self.event_block(start, end);
            search = end + 1;
        }
        Ok(())
    }

    /// Index of the `}` closing the block whose `{` was before `start`.
    fn close(&self, start: usize) -> Option<usize> {
        let mut depth = 1usize;
        let mut i = start;
        while i < self.b.len() {
            match self.b[i] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn event_block(&mut self, start: usize, end: usize) {
        let body = &self.b[start..end];
        let Some(name) = find_name(body) else { return };
        let Some(id) = find_id(body) else { return };
        let stream_id = find_number(body, b"stream_id").unwrap_or(0);
        let fields = match find_struct(body, b"fields") {
            Some(inner) => parse_fields(inner),
            None => Vec::new(),
        };
        let mut size = 0u64;
        for (_, kind) in &fields {
            size = size.saturating_add(kind.size());
        }
        self.layouts.insert(
            (stream_id, id),
            Layout {
                name: name.to_owned(),
                fields,
                size,
            },
        );
    }

    /// `packet.header := struct {...}` and `packet.context := struct {...}`.
    ///
    /// Like `events`, parsed structs never overlap: scanning resumes after the `};` just consumed.
    fn packet(&mut self) -> Result<(), MetadataError> {
        for keyword in [b"packet.header".as_slice(), b"packet.context".as_slice()] {
            let mut search = 0;
            while let Some(p) = find(self.b, search, keyword) {
                match find_struct_at(self.b, p + keyword.len(), b":=struct") {
                    StructScan::Parsed(inner, after) => {
                        for (name, size) in packet_field_decls(inner) {
                            if size == Some(2) && name == "packet_size" {
                                self.framed = true;
                            }
                            self.packet_fields.push((name, size));
                        }
                        search = after;
                    }
                    StructScan::NotStruct => search = p + keyword.len(),
                    StructScan::Unterminated => {
                        return Err(self.err(p, "unterminated packet struct"))
                    }
                }
            }
        }
        Ok(())
    }
}

/// Leftmost occurrence of `sub` at or after `from`.
fn find(b: &[u8], from: usize, sub: &[u8]) -> Option<usize> {
    if sub.is_empty() || from > b.len() {
        return None;
    }
    b[from..]
        .windows(sub.len())
        .position(|w| w == sub)
        .map(|p| from + p)
}

/// `name = <ident> ;`, the leftmost match, like the viewer's unanchored search.
fn find_name(body: &[u8]) -> Option<&str> {
    let mut search = 0;
    while let Some(p) = find(body, search, b"name") {
        search = p + 1;
        let mut i = skip_ws(body, p + 4);
        if body.get(i) != Some(&b'=') {
            continue;
        }
        i = skip_ws(body, i + 1);
        let Some(end) = scan_ident(body, i) else {
            continue;
        };
        if body.get(skip_ws(body, end)) == Some(&b';') {
            return std::str::from_utf8(&body[i..end]).ok();
        }
    }
    None
}

/// `id = <number> ;` not part of a longer word (so not `stream_id`).
fn find_id(body: &[u8]) -> Option<u64> {
    let mut search = 0;
    while let Some(p) = find(body, search, b"id") {
        search = p + 1;
        if p > 0 && is_word(body[p - 1]) {
            continue;
        }
        if let Some((value, _)) = scan_number(body, p + 2) {
            return Some(value);
        }
    }
    None
}

/// `stream_id = <number> ;`.
fn find_number(body: &[u8], keyword: &[u8]) -> Option<u64> {
    let mut search = 0;
    while let Some(p) = find(body, search, keyword) {
        search = p + 1;
        if let Some((value, _)) = scan_number(body, p + keyword.len()) {
            return Some(value);
        }
    }
    None
}

/// What `find_struct_at` made of the text after a keyword.
enum StructScan<'a> {
    /// The struct body, and the index just past its `};`.
    Parsed(&'a [u8], usize),
    /// Not a `:= struct { ...` here; only the keyword and the infix were looked at.
    NotStruct,
    /// `:= struct {` is there but nothing closes it.
    Unterminated,
}

/// The body of `<keyword>` ... `:= struct { ... };`, the leftmost match, non-greedy to `};`.
fn find_struct<'a>(body: &'a [u8], keyword: &[u8]) -> Option<&'a [u8]> {
    let p = find(body, 0, keyword)?;
    match find_struct_at(body, p + keyword.len(), b":=struct") {
        StructScan::Parsed(inner, _) => Some(inner),
        _ => None,
    }
}

fn find_struct_at<'a>(body: &'a [u8], mut i: usize, infix: &[u8]) -> StructScan<'a> {
    let mut j = 0;
    while j < infix.len() {
        while body.get(i).is_some_and(|&c| is_ws(c)) {
            i += 1;
        }
        if body.get(i) != infix.get(j) {
            return StructScan::NotStruct;
        }
        i += 1;
        j += 1;
    }
    i = skip_ws(body, i);
    if body.get(i) != Some(&b'{') {
        return StructScan::NotStruct;
    }
    let open = i + 1;
    let mut p = open;
    while let Some(q) = find(body, p, b"}") {
        if body.get(skip_ws(body, q + 1)) == Some(&b';') {
            return StructScan::Parsed(&body[open..q], skip_ws(body, q + 1) + 1);
        }
        p = q + 1;
    }
    StructScan::Unterminated
}

/// Packet struct declarations as (name, byte size); `None` size for unknown types.
fn packet_field_decls(body: &[u8]) -> Vec<(String, Option<u64>)> {
    let mut fields = Vec::new();
    for decl in body.split(|&c| c == b';') {
        if let Some((name, kind)) = parse_field_decl(decl) {
            match kind {
                Kind::Str(_) => fields.push((name, None)),
                kind => fields.push((name, Some(kind.size()))),
            }
        }
    }
    fields
}

// ---------------------------------------------------------------- decoding --

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(i..i + 8)?.try_into().ok()?))
}

fn read_field<'a>(b: &'a [u8], off: usize, kind: Kind) -> Option<Value<'a>> {
    Some(match kind {
        Kind::U8 => Value::Unsigned(*b.get(off)? as u64),
        Kind::U16 => Value::Unsigned(u16_at(b, off)? as u64),
        Kind::U32 => Value::Unsigned(u32_at(b, off)? as u64),
        Kind::U64 => Value::Unsigned(u64_at(b, off)?),
        Kind::I8 => Value::Signed(*b.get(off)? as i8 as i64),
        Kind::I32 => {
            Value::Signed(i32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?) as i64)
        }
        Kind::Str(n) => {
            let n = usize::try_from(n).ok()?;
            let raw = b.get(off..off.checked_add(n)?)?;
            let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
            match std::str::from_utf8(&raw[..end]) {
                Ok(s) => Value::Text(s),
                Err(e) => Value::Text(std::str::from_utf8(&raw[..e.valid_up_to()]).unwrap_or("")),
            }
        }
    })
}

struct Decoder<'a> {
    md: &'a Metadata,
    bytes: &'a [u8],
    pos: usize,
    done: bool,
    in_packet: bool,
    /// First byte of the packet being read; the first event of a packet starts there.
    packet_start: usize,
    event_off: usize,
    packet_end: usize,
    stream: u64,
}

impl<'a> Decoder<'a> {
    fn decode_err(&mut self, offset: usize, reason: &str) -> DecodeError {
        self.done = true;
        DecodeError {
            offset,
            reason: reason.to_owned(),
        }
    }

    fn err(&mut self, offset: usize, reason: &str) -> Result<Event<'a>, DecodeError> {
        Err(self.decode_err(offset, reason))
    }

    /// One event starting at `off`; the event may not reach past `end`.
    /// `report` is the offset to name in the event and in any error: the packet start when this
    /// is the packet's first event, since its header belongs to that event.
    /// On success returns the event and the offset of the byte after it.
    fn event_at(
        &mut self,
        off: usize,
        end: usize,
        stream: u64,
        report: usize,
    ) -> Option<Result<Event<'a>, DecodeError>> {
        let b = self.bytes;
        let md = self.md;
        let (Some(timestamp_ns), Some(id)) = (u64_at(b, off), u16_at(b, off.checked_add(8)?))
        else {
            return Some(self.err(report, "truncated event header"));
        };
        let layout = match md.layouts.get(&(stream, u64::from(id))) {
            Some(layout) => layout,
            None => return Some(self.err(report, "unknown event id")),
        };
        let total = match 10u64
            .checked_add(layout.size)
            .and_then(|t| usize::try_from(t).ok())
        {
            Some(total) => total,
            None => return Some(self.err(report, "event too large")),
        };
        let next = match off.checked_add(total) {
            Some(next) if next <= end => next,
            _ => return Some(self.err(report, "truncated event")),
        };
        let mut fields = Vec::with_capacity(layout.fields.len());
        let mut at = off + 10;
        for (name, kind) in &layout.fields {
            match read_field(b, at, *kind) {
                Some(value) => fields.push((name.as_str(), value)),
                None => return Some(self.err(report, "truncated event")),
            }
            at += usize::try_from(kind.size()).unwrap_or(usize::MAX);
        }
        if self.in_packet {
            self.event_off = next;
        } else {
            self.pos = next;
        }
        Some(Ok(Event {
            offset: report,
            timestamp_ns,
            id,
            name: &layout.name,
            fields,
        }))
    }

    /// Reads the packet header at `pos`; on success enters the packet.
    fn packet_header(&mut self) -> Result<(), DecodeError> {
        let (Some(raw_stream), Some(bits)) = (
            u16_at(self.bytes, self.pos),
            u16_at(self.bytes, self.pos.saturating_add(2)),
        ) else {
            return Err(self.decode_err(self.pos, "truncated packet header"));
        };
        if bits % 8 != 0 {
            return Err(self.decode_err(self.pos, "packet size is not a whole number of bytes"));
        }
        if u64::from(bits) / 8 < self.md.packet_header {
            return Err(self.decode_err(self.pos, "packet smaller than its header"));
        }
        let size = usize::from(bits) / 8;
        if self
            .pos
            .checked_add(size)
            .map_or(true, |end| end > self.bytes.len())
        {
            return Err(self.decode_err(self.pos, "truncated packet"));
        }
        let header = usize::try_from(self.md.packet_header).unwrap_or(usize::MAX);
        self.stream = match self.md.stream_id_at {
            Some(at) => match u16_at(
                self.bytes,
                self.pos
                    .saturating_add(usize::try_from(at).unwrap_or(usize::MAX)),
            ) {
                Some(raw) => u64::from(raw),
                None => return Err(self.decode_err(self.pos, "truncated packet")),
            },
            None => u64::from(raw_stream),
        };
        let event_off = match self.pos.checked_add(header) {
            Some(off) => off,
            None => return Err(self.decode_err(self.pos, "truncated packet")),
        };
        if event_off > self.pos.saturating_add(size) {
            return Err(self.decode_err(self.pos, "truncated packet"));
        }
        self.packet_start = self.pos;
        self.packet_end = self.pos + size;
        self.event_off = event_off;
        self.in_packet = true;
        Ok(())
    }
}

impl<'a> Iterator for Decoder<'a> {
    type Item = Result<Event<'a>, DecodeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            if !self.in_packet {
                if self.pos == self.bytes.len() {
                    self.done = true;
                    return None;
                }
                if self.md.framed {
                    if let Err(error) = self.packet_header() {
                        self.done = true;
                        return Some(Err(error));
                    }
                }
            }
            if self.in_packet {
                if self.event_off == self.packet_end {
                    self.in_packet = false;
                    self.pos = self.packet_end;
                    continue;
                }
                // The first event of a packet starts at the packet's own first byte: its header
                // is part of it, so errors and offsets there name the packet start.
                let header = usize::try_from(self.md.packet_header).unwrap_or(usize::MAX);
                let report = if self.packet_start.checked_add(header) == Some(self.event_off) {
                    self.packet_start
                } else {
                    self.event_off
                };
                return self.event_at(self.event_off, self.packet_end, self.stream, report);
            }
            return self.event_at(self.pos, self.bytes.len(), 0, self.pos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Like Zephyr's main branch: `stream_id` and `packet_size` (bits) before each event.
    const FRAMED: &str = "\
trace {
    major = 1;
    packet.header := struct {
        uint16_t stream_id;
    };
};
stream {
    id = 0;
    packet.context := struct {
        uint16_t packet_size;
    };
};
event {
    stream_id = 0;
    name = boot;
    id = 0x10;
    fields := struct {
        uint32_t x;
    };
};
";

    /// Like Zephyr v4.5.0: no packet header at all.
    const UNFRAMED: &str = "\
struct event_header {
    uint64_t timestamp;
    uint16_t id;
};
event {
    stream_id = 0;
    name = boot;
    id = 0x10;
    fields := struct {
        uint32_t x;
    };
};
event {
    stream_id = 0;
    name = idle;
    id = 0x11;
    fields := struct {
        uint32_t x;
    };
};
";

    fn event(ts: u64, id: u16, x: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ts.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&x.to_le_bytes());
        bytes
    }

    /// Packet header naming its total size in bits, which includes these 4 bytes.
    fn header(total_bytes: u16) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&(total_bytes * 8).to_le_bytes());
        bytes
    }

    /// (offset, id or error reason) per decoded item, as the caller sees them.
    fn decoded(md: &Metadata, bytes: &[u8]) -> Vec<(usize, Result<u16, String>)> {
        md.events(bytes)
            .map(|item| match item {
                Ok(event) => (event.offset, Ok(event.id)),
                Err(error) => (error.offset, Err(error.reason)),
            })
            .collect()
    }

    fn text_of(prefix: &str, line: &str, times: usize) -> String {
        let mut text = String::from(prefix);
        for _ in 0..times {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    const ONE_EVENT: &str = "event { name = a; id = 1; fields := struct { uint8_t x; }; };\n";

    #[test]
    fn parses_sibling_event_blocks() {
        let md = Metadata::parse(UNFRAMED).unwrap();
        assert_eq!(md.layouts.len(), 2);
        assert!(!md.framed);
        let md = Metadata::parse(FRAMED).unwrap();
        assert!(md.framed);
        assert_eq!(md.packet_header, 4);
        assert_eq!(md.stream_id_at, Some(0));
    }

    #[test]
    fn framed_offsets_start_at_the_packet_header() {
        let md = Metadata::parse(FRAMED).unwrap();
        let mut bytes = header(4 + 14 + 14);
        bytes.extend_from_slice(&event(100, 0x10, 7));
        bytes.extend_from_slice(&event(200, 0x10, 8));
        // the first event of each packet is reported at the packet's first byte, not 4 past it
        let mut bytes2 = bytes.clone();
        bytes2.extend_from_slice(&header(4 + 14));
        bytes2.extend_from_slice(&event(300, 0x10, 9));
        assert_eq!(
            decoded(&md, &bytes2),
            vec![(0, Ok(0x10)), (18, Ok(0x10)), (32, Ok(0x10))]
        );
        assert_eq!(decoded(&md, &bytes), vec![(0, Ok(0x10)), (18, Ok(0x10))]);
    }

    #[test]
    fn framed_errors_name_the_start_of_the_broken_event() {
        let md = Metadata::parse(FRAMED).unwrap();
        // unknown id in the packet's first event: the header bytes belong to that event
        let mut bytes = header(4 + 14);
        bytes.extend_from_slice(&event(100, 0x99, 7));
        assert_eq!(
            decoded(&md, &bytes),
            vec![(0, Err("unknown event id".into()))]
        );
        // truncated first event, reported at the packet start too
        let mut bytes = header(4 + 12);
        bytes.extend_from_slice(&event(100, 0x10, 7));
        assert_eq!(
            decoded(&md, &bytes),
            vec![(0, Err("truncated event".into()))]
        );
        // a later event keeps its own position
        let mut bytes = header(4 + 14 + 8);
        bytes.extend_from_slice(&event(100, 0x10, 7));
        bytes.extend_from_slice(&event(200, 0x10, 8));
        assert_eq!(
            decoded(&md, &bytes),
            vec![(0, Ok(0x10)), (18, Err("truncated event".into()))]
        );
        let mut bytes = header(4 + 14 + 14);
        bytes.extend_from_slice(&event(100, 0x10, 7));
        bytes.extend_from_slice(&event(200, 0x99, 8));
        assert_eq!(
            decoded(&md, &bytes),
            vec![(0, Ok(0x10)), (18, Err("unknown event id".into()))]
        );
    }

    #[test]
    fn unframed_offsets_are_the_event_starts() {
        let md = Metadata::parse(UNFRAMED).unwrap();
        let mut bytes = event(100, 0x10, 7);
        bytes.extend_from_slice(&event(200, 0x11, 8));
        assert_eq!(decoded(&md, &bytes), vec![(0, Ok(0x10)), (14, Ok(0x11))]);
        bytes.truncate(20);
        assert_eq!(
            decoded(&md, &bytes),
            vec![(0, Ok(0x10)), (14, Err("truncated event header".into()))]
        );
    }

    // Untrusted metadata: nothing may be parsed twice, and no input may cost more than its size.

    #[test]
    fn repeated_packet_struct_openers_parse_the_struct_once() {
        // 2000 openers, one struct body: the fields are parsed once, not 2000 times over.
        let mut text = String::from(ONE_EVENT);
        for _ in 0..2000 {
            text.push_str("packet.header := struct {;\n");
        }
        text.push_str("uint16_t packet_size;\n");
        for _ in 0..20000 {
            text.push_str("uint8_t a;\n");
        }
        text.push_str("};\n");
        assert!(text.len() < 300_000, "the input is small on purpose");
        let start = Instant::now();
        let md = Metadata::parse(&text).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "parsing did not stay linear"
        );
        assert!(md.framed);
        // the one struct there: `packet_size` plus 20000 `a`s, not 2000 copies of them
        assert_eq!(md.packet_header, 2 + 20000);
    }

    #[test]
    fn unterminated_packet_struct_is_an_error() {
        let text = text_of(ONE_EVENT, "packet.header := struct {\nuint8_t a;", 1000);
        let start = Instant::now();
        let error = Metadata::parse(&text).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "parsing did not stay linear"
        );
        assert!(error.to_string().contains("unterminated"), "{error}");
    }

    #[test]
    fn nested_event_openers_do_not_duplicate_their_fields() {
        let mut text = String::new();
        for n in 0..500 {
            text.push_str(&format!("event {{\nname = e{n};\nid = {n};\n"));
        }
        text.push_str("fields := struct {\n");
        for _ in 0..5000 {
            text.push_str("uint8_t a;\n");
        }
        text.push_str("};\n");
        text.push_str(&"};\n".repeat(500));
        let start = Instant::now();
        let md = Metadata::parse(&text).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "parsing did not stay linear"
        );
        assert_eq!(md.layouts.len(), 1);
        assert_eq!(md.layouts.values().next().unwrap().fields.len(), 5000);
    }

    #[test]
    fn unterminated_event_block_is_an_error() {
        let mut text = String::new();
        for n in 0..1000 {
            text.push_str(&format!("event {{\nname = e{n};\nid = {n};\n"));
        }
        text.push_str("fields := struct {\nuint8_t a;\n};\n");
        let start = Instant::now();
        let error = Metadata::parse(&text).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "parsing did not stay linear"
        );
        assert!(
            error.to_string().contains("unterminated event block"),
            "{error}"
        );
    }
}
