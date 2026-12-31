//! A legacy Claude PostToolUse listener. Only wake on a ticket minted for a wait.
//! Named events carry no commands, output, paths or conversation contents.
use serde_json::Value;
use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject,
};

pub struct Bell {
    ready: OwnedHandle,
    unread: OwnedHandle,
}

fn event(id: &str, ready: bool, create: bool) -> Option<OwnedHandle> {
    let suffix = if ready { "done" } else { "unread" };
    let path: Vec<_> = format!(r"Local\PwshPool.v8.{id}.{suffix}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    // SAFETY: the UTF-16 name lives through each call. We own each returned
    // non-inheritable handle. Consumers request SYNCHRONIZE access only.
    unsafe {
        let raw = if create {
            CreateEventW(
                std::ptr::null(),
                ready as i32,
                (!ready) as i32,
                path.as_ptr(),
            )
        } else {
            OpenEventW(0x00100000, 0, path.as_ptr())
        };
        if raw.is_null() {
            return None;
        }
        let existed = create && GetLastError() == ERROR_ALREADY_EXISTS;
        let handle = OwnedHandle::from_raw_handle(raw);
        (!existed).then_some(handle)
    }
}

impl Bell {
    pub fn new(id: &str, create: bool) -> Option<Self> {
        Some(Self {
            ready: event(id, true, create)?,
            unread: event(id, false, create)?,
        })
    }
    pub fn ring(&self) {
        // SAFETY: held live for the duration of the signal.
        unsafe {
            SetEvent(self.ready.as_raw_handle());
        }
    }
    pub fn claim(&self) -> bool {
        // SAFETY: an auto-reset event chooses one consumer across processes.
        unsafe { WaitForSingleObject(self.unread.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
    fn wait(&self) -> bool {
        // SAFETY: never retain the handle beyond this bounded wait.
        unsafe { WaitForSingleObject(self.ready.as_raw_handle(), 1_815_000) == WAIT_OBJECT_0 }
    }
}

fn ticket(payload: &Value, depth: u8) -> Option<String> {
    if depth > 5 {
        return None;
    }
    if payload["background"] == true
        && payload["duplicate"] == false
        && payload["completion_hook"] == true
    {
        let id = payload["wait_id"].as_str()?;
        let hex = id.strip_prefix("wait-")?;
        return (hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| id.to_owned());
    }
    match payload {
        Value::String(s) => ticket(&serde_json::from_str(s).ok()?, depth + 1),
        Value::Array(a) => a.iter().take(3).find_map(|v| ticket(v, depth + 1)),
        Value::Object(_) => ["text", "content", "result"]
            .into_iter()
            .find_map(|key| ticket(&payload[key], depth + 1)),
        _ => None,
    }
}

pub fn notify() -> Option<String> {
    let msg: Value = serde_json::from_reader(io::stdin().lock().take(1 << 20)).ok()?;
    if msg["hook_event_name"] != "PostToolUse" || msg["tool_name"] != "mcp__pwsh_pool__wait" {
        return None;
    }
    // Some Claude worker transports join async hooks before yielding the
    // tool result. The scoped Stop handler already tracks these tickets.
    if msg["agent_id"].is_string() || msg["tool_input"]["background"] == true {
        return None;
    }
    let id = ticket(&msg["tool_response"], 0)?;
    let bell = Bell::new(&id, false)?;
    (bell.wait() && bell.claim()).then_some(id)
}

pub fn wait_any(bells: &[&Bell], timeout: u32) -> bool {
    use windows_sys::Win32::System::Threading::WaitForMultipleObjects;
    let handles: Vec<_> = bells
        .iter()
        .take(64)
        .map(|b| b.ready.as_raw_handle())
        .collect();
    if handles.is_empty() {
        return false;
    }
    // SAFETY: handle owners remain borrowed until the bounded wait returns.
    let result =
        unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout) };
    result.wrapping_sub(WAIT_OBJECT_0) < handles.len() as u32
}
