//! `embed_log_trace::Viewer` behind a plain C interface (`docs/trace-viewer.md`).

use embed_log_trace::{Gap, GapReason, Metadata, Viewer};

struct Handle {
    metadata: Metadata,
    viewer: Viewer,
    left: Vec<u8>,
    response: Vec<u8>,
}

static mut HANDLES: Vec<Option<Box<Handle>>> = Vec::new();
static mut ERROR_RESPONSE: Vec<u8> = Vec::new();

fn bytes_at<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

unsafe fn error_ptr(reason: &str) -> *mut u8 {
    let response = &mut *std::ptr::addr_of_mut!(ERROR_RESPONSE);
    let text = serde_json::json!({"error": reason}).to_string();
    response.clear();
    response.extend_from_slice(&(text.len() as u32).to_le_bytes());
    response.extend_from_slice(text.as_bytes());
    response.as_mut_ptr()
}

unsafe fn with_handle_mut<R>(handle: u32, f: impl FnOnce(&mut Handle) -> R) -> Option<R> {
    let handles = &mut *std::ptr::addr_of_mut!(HANDLES);
    let index = handle.checked_sub(1)? as usize;
    handles.get_mut(index)?.as_deref_mut().map(f)
}

fn parse_gaps(bytes: &[u8]) -> Result<Vec<Gap>, ()> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| ())?;
    let items = value.as_array().ok_or(())?;
    let mut gaps = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object().ok_or(())?;
        let offset = obj
            .get("offset")
            .and_then(serde_json::Value::as_u64)
            .ok_or(())?;
        let reason = match obj.get("reason").and_then(serde_json::Value::as_str) {
            Some("link") => GapReason::Link,
            Some("device") => GapReason::Device,
            _ => return Err(()),
        };
        let events = match obj.get("events") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(u32::try_from(value.as_u64().ok_or(())?).map_err(|_| ())?),
        };
        gaps.push(Gap {
            offset,
            reason,
            events,
        });
    }
    Ok(gaps)
}

impl Handle {
    fn new(metadata: Metadata) -> Self {
        let viewer = Viewer::new(metadata.clone());
        Self {
            metadata,
            viewer,
            left: Vec::new(),
            response: Vec::new(),
        }
    }

    fn push(&mut self, bytes: &[u8], gaps: &[Gap]) -> Result<(), ()> {
        self.left.extend_from_slice(bytes);
        let complete = self.metadata.whole_events(&self.left);
        let truncated = if complete == self.left.len() {
            true
        } else {
            let rest = &self.left[complete..];
            matches!(
                self.metadata.events(rest).next(),
                Some(Err(error)) if error.reason.starts_with("truncated")
            )
        };
        if !truncated {
            if complete > 0 {
                let _ = self.viewer.push(&self.left[..complete], gaps);
            }
            self.left.clear();
            return Err(());
        }
        if self.viewer.push(&self.left[..complete], gaps).is_err() {
            self.left.clear();
            return Err(());
        }
        if complete > 0 {
            self.left.drain(..complete);
        }
        Ok(())
    }

    fn query(&mut self, bytes: &[u8]) -> *mut u8 {
        let text = match std::str::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return unsafe { error_ptr("question is not valid UTF-8") },
        };
        let answer = self.viewer.query(text);
        let len = match u32::try_from(answer.len()) {
            Ok(len) => len,
            Err(_) => return unsafe { error_ptr("answer is too large") },
        };
        self.response.clear();
        self.response.extend_from_slice(&len.to_le_bytes());
        self.response.extend_from_slice(answer.as_bytes());
        self.response.as_mut_ptr()
    }
}

#[no_mangle]
pub extern "C" fn trace_alloc(len: usize) -> *mut u8 {
    let size = len.max(1);
    let layout = match std::alloc::Layout::from_size_align(size, 1) {
        Ok(layout) => layout,
        Err(_) => return std::ptr::null_mut(),
    };
    unsafe { std::alloc::alloc(layout) }
}

#[no_mangle]
pub extern "C" fn trace_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    let size = len.max(1);
    if let Ok(layout) = std::alloc::Layout::from_size_align(size, 1) {
        unsafe { std::alloc::dealloc(ptr, layout) };
    }
}

#[no_mangle]
pub extern "C" fn trace_open(metadata: *const u8, len: usize) -> u32 {
    let Some(bytes) = bytes_at(metadata, len) else {
        return 0;
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return 0;
    };
    let Ok(metadata) = Metadata::parse(text) else {
        return 0;
    };
    let handles = unsafe { &mut *std::ptr::addr_of_mut!(HANDLES) };
    let index = match handles.iter().position(|slot| slot.is_none()) {
        Some(index) => index,
        None => {
            handles.push(None);
            handles.len() - 1
        }
    };
    handles[index] = Some(Box::new(Handle::new(metadata)));
    match u32::try_from(index + 1) {
        Ok(handle) => handle,
        Err(_) => {
            handles[index] = None;
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn trace_push(
    handle: u32,
    bytes: *const u8,
    len: usize,
    gaps: *const u8,
    gaps_len: usize,
) -> i32 {
    let Some(input) = bytes_at(bytes, len) else {
        return 1;
    };
    let Some(gaps_bytes) = bytes_at(gaps, gaps_len) else {
        return 1;
    };
    let gaps = match parse_gaps(gaps_bytes) {
        Ok(gaps) => gaps,
        Err(()) => return 1,
    };
    match unsafe { with_handle_mut(handle, |handle| handle.push(input, &gaps)) } {
        Some(Ok(())) => 0,
        _ => 1,
    }
}

#[no_mangle]
pub extern "C" fn trace_ticks_per_sec(handle: u32, n: u32) {
    let _ = unsafe { with_handle_mut(handle, |handle| handle.viewer.ticks_per_sec(n)) };
}

#[no_mangle]
pub extern "C" fn trace_clock(handle: u32, time: u64, host_ms: f64) {
    let _ = unsafe { with_handle_mut(handle, |handle| handle.viewer.clock(time, host_ms)) };
}

#[no_mangle]
pub extern "C" fn trace_query(handle: u32, text: *const u8, len: usize) -> *mut u8 {
    let Some(bytes) = bytes_at(text, len) else {
        return unsafe { error_ptr("bad question pointer") };
    };
    match unsafe { with_handle_mut(handle, |handle| handle.query(bytes)) } {
        Some(ptr) => ptr,
        None => unsafe { error_ptr("trace handle is not open") },
    }
}

#[no_mangle]
pub extern "C" fn trace_close(handle: u32) {
    let handles = unsafe { &mut *std::ptr::addr_of_mut!(HANDLES) };
    if let Some(index) = handle.checked_sub(1) {
        if let Some(slot) = handles.get_mut(index as usize) {
            *slot = None;
        }
    }
}
