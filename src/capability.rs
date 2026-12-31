//! Advisory edit capability. No snapshot, journal, source text or write grant.
use crate::{editor, policy, transaction};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

fn allowed(code: &str) -> bool {
    matches!(code, "READY" | "NEW_FILE")
}

pub(crate) fn hint(code: &str) -> Value {
    json!({"editable":allowed(code),"code":code})
}

// Classify names without touching the filesystem. Keep configuration, reserved
// words and sensitive path rules in the same validator used for actual editing.
fn rejection(name: &str) -> Option<&'static str> {
    if name.contains(['\\', ':'])
        || name.chars().count() > 768
        || name.split('/').any(|v| matches!(v, "" | "." | ".."))
    {
        return Some("INVALID_PATH");
    }
    let error = policy::validate(name).err()?;
    Some(match error.as_str() {
        "protected configuration" | "protected tool instructions" => "PROTECTED_CONFIG",
        "excluded path" => "PROTECTED_PATH",
        _ => "UNSUPPORTED_FILE",
    })
}

pub(crate) fn read_hint(
    name: &str,
    size: u64,
    mixed: bool,
    stamp: Option<transaction::Stamp>,
) -> Value {
    let code = rejection(name).unwrap_or({
        if stamp.is_some_and(|s| s.readonly) {
            "READ_ONLY"
        } else if size > editor::LIMIT as u64 {
            "SIZE_LIMIT"
        } else if mixed {
            "MIXED_EOL"
        } else if stamp.is_some() {
            "READY"
        } else {
            "NEEDS_PREFLIGHT"
        }
    });
    hint(code)
}

// Check the open handle before consuming any bytes, including hardlink count,
// final path and exact case. Refuse concurrent writers during this single read.
fn probe(root: &Path, name: &str, remaining: &mut usize) -> Result<&'static str, &'static str> {
    let path = policy::target(root, name).map_err(|_| "UNSAFE_PATH")?;
    let file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(2) => return Ok("NEW_FILE"),
        Err(_) => return Err("UNAVAILABLE"),
    };
    let stamp = transaction::read_stamp(&file, &path).map_err(|_| "UNSAFE_PATH")?;
    let meta = file.metadata().map_err(|_| "UNAVAILABLE")?;
    if stamp.readonly {
        return Err("READ_ONLY");
    }
    if meta.len() > editor::LIMIT as u64 {
        return Err("SIZE_LIMIT");
    }
    let size = meta.len() as usize;
    *remaining = remaining.checked_sub(size).ok_or("BATCH_LIMIT")?;
    let mut bytes = Vec::with_capacity(size);
    file.take(meta.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "UNAVAILABLE")?;
    if bytes.len() != size {
        return Err("UNAVAILABLE");
    }
    editor::decode(Some(&bytes)).map_err(|_| "UNSUPPORTED_CONTENT")?;
    if editor::mixed_eol(&bytes) {
        return Err("MIXED_EOL");
    }
    Ok("READY")
}

pub fn check(a: &Value) -> Result<Value, String> {
    let root = Path::new(a["cwd"].as_str().ok_or("Missing cwd")?);
    let files = a["files"]
        .as_array()
        .filter(|v| (1..=24).contains(&v.len()))
        .ok_or("Provide 1..24 preflight paths")?;
    let names = files
        .iter()
        .map(|item| item["path"].as_str().ok_or("Missing path"))
        .collect::<Result<Vec<_>, _>>()?;
    let mut counts = HashMap::new();
    for name in &names {
        *counts.entry(name.to_lowercase()).or_insert(0) += 1;
    }
    let mut remaining = editor::BATCH;
    let mut rows = Vec::with_capacity(names.len());
    let mut editable = true;
    let identity = policy::workspace(root, false).ok();
    for name in names {
        let code = if let Some(reason) = rejection(name) {
            reason
        } else if identity.is_none() {
            "INVALID_WORKSPACE"
        } else if counts[&name.to_lowercase()] > 1 {
            "DUPLICATE_PATH"
        } else {
            probe(root, name, &mut remaining).unwrap_or_else(|reason| reason)
        };
        editable &= allowed(code);
        rows.push(json!({"path":name,"editable":allowed(code),"code":code}));
    }
    if identity.is_some_and(|stamp| policy::confirm(root, &stamp).is_err()) {
        return Err("Workspace changed during preflight".into());
    }
    Ok(
        json!({"ok":true,"editable":editable,"files":rows,"exit_code":0,"stderr":"","truncated":false,
        "next":if editable {"Use an authorized version or edit_snapshot. Commit still validates all files."}
        else {"Keep blocked paths out of edits. Resolve required dependencies before committing. Never bypass protections."}}),
    )
}
