//! Each stream owns its storage. Only the task holding this Log can read it.
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::sync::Mutex;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
};

const PREVIEW: usize = 16 * 1024;
const LIMIT: usize = 8 * 1024 * 1024;
const GAP: &str = "\n... [truncated] ...\n";

// Remember split escape sequences, including OSC hyperlinks and their terminators.
#[derive(Default, Clone, Copy)]
enum Escape {
    #[default]
    Plain,
    Esc,
    Intermediate,
    Csi,
    Payload,
    Terminator,
}

impl Escape {
    fn keep(&mut self, b: u8) -> bool {
        use Escape::*;
        *self = match (*self, b) {
            (Payload | Terminator, 7) | (Terminator, b'\\') => Plain,
            (Payload | Terminator, 27) => Terminator,
            (Payload | Terminator, _) => Payload,
            (_, 27) => Esc,
            (Plain, _) => return true,
            (Esc, b'[') => Csi,
            (Esc, b']' | b'P' | b'X' | b'^' | b'_') => Payload,
            (Esc | Intermediate, 0x20..=0x2f) => Intermediate,
            (Csi, 0x20..=0x3f) => Csi,
            (_, 0x30..=0x7e) => Plain,
            _ => {
                *self = Plain;
                return true;
            }
        };
        false
    }
}

#[cfg(test)]
pub fn clean(s: &str) -> String {
    let mut escape = Escape::default();
    let mut out = s.to_owned();
    out.retain(|c| escape.keep(if c.is_ascii() { c as u8 } else { 0xff }));
    out
}

fn temporary() -> io::Result<File> {
    let name = format!("pwsh-pool-{}.log", uuid::Uuid::new_v4());
    OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .share_mode(0)
        .attributes(FILE_ATTRIBUTE_TEMPORARY)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(std::env::temp_dir().join(name))
}

#[derive(Default)]
pub struct Log {
    escape: Escape,
    prefix: Vec<u8>,
    tail: VecDeque<u8>,
    // Only bytes after the inline prefix are on disk. No pathname is retained.
    spill: Option<Mutex<File>>,
    stored: usize,
    total: u64,
}

// Move an interior UTF-8 offset back to the lead byte, leaving binary data alone.
fn boundary(data: &[u8], at: usize) -> usize {
    if !matches!(data.get(at), Some(0x80..=0xbf)) {
        return at;
    }
    for i in (at.saturating_sub(3)..at).rev() {
        let width = match data[i] {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => continue,
        };
        if i + width > at
            && data
                .get(i..i + width)
                .is_some_and(|v| std::str::from_utf8(v).is_ok())
        {
            return i;
        }
    }
    at
}

impl Log {
    pub fn push(&mut self, data: &[u8]) {
        if matches!(self.escape, Escape::Plain) && !data.contains(&27) {
            self.append(data);
        } else {
            let mut bytes = data.to_vec();
            bytes.retain(|&b| self.escape.keep(b));
            self.append(&bytes);
        }
    }

    fn append(&mut self, data: &[u8]) {
        let n = data.len().min(PREVIEW - self.prefix.len());
        self.prefix.extend_from_slice(&data[..n]);
        self.total = self.total.saturating_add(n as u64);
        self.stored += n;
        let rest = &data[n..];
        if rest.is_empty() {
            return;
        }

        const HALF: usize = PREVIEW / 2;
        if self.tail.is_empty() && rest.len() < HALF {
            self.tail.extend(&self.prefix[HALF..]);
        }
        let tail = &rest[rest.len().saturating_sub(HALF)..];
        let discard = (self.tail.len() + tail.len()).saturating_sub(HALF);
        self.tail.drain(..discard);
        self.tail.extend(tail);

        // A failed write seals the contiguous prefix, but the reader must keep
        // draining the pipe and updating the preview, even on a full disk.
        let n = rest.len().min(LIMIT - self.stored);
        if n > 0 && self.total == self.stored as u64 && self.write(&rest[..n]).is_ok() {
            self.stored += n;
        }
        self.total = self.total.saturating_add(rest.len() as u64);
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.spill.is_none() {
            self.spill = Some(Mutex::new(temporary()?));
        }
        let file = self
            .spill
            .as_mut()
            .unwrap()
            .get_mut()
            .map_err(|_| io::ErrorKind::Other)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(bytes)
    }

    fn range(&self, start: usize, end: usize) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::with_capacity(end - start);
        if start < PREVIEW {
            bytes.extend_from_slice(&self.prefix[start..end.min(PREVIEW)]);
        }
        if end > PREVIEW {
            let error = "Temporary log could not be read";
            let mut file = self
                .spill
                .as_ref()
                .ok_or(error)?
                .lock()
                .map_err(|_| error)?;
            let n = bytes.len();
            bytes.resize(end - start, 0);
            file.seek(SeekFrom::Start(start.saturating_sub(PREVIEW) as u64))
                .and_then(|_| file.read_exact(&mut bytes[n..]))
                .map_err(|_| error)?;
        }
        Ok(bytes)
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub fn cut(&self) -> bool {
        self.total > PREVIEW as u64 || String::from_utf8_lossy(&self.prefix).len() > PREVIEW
    }

    pub fn text(&self) -> String {
        let prefix = String::from_utf8_lossy(&self.prefix);
        if self.total <= PREVIEW as u64 && prefix.len() <= PREVIEW {
            return prefix.into_owned();
        }
        let half = (PREVIEW - GAP.len()) / 2;
        let tail = self.tail.iter().copied().collect::<Vec<_>>();
        let suffix = String::from_utf8_lossy(if tail.is_empty() { &self.prefix } else { &tail });
        let left = boundary(prefix.as_bytes(), half);
        let mut right = suffix.len().saturating_sub(half);
        while !suffix.is_char_boundary(right) {
            right += 1;
        }
        format!("{}{}{}", &prefix[..left], GAP, &suffix[right..])
    }

    /// Offsets count bytes after escape removal. has_more refers to pagination,
    /// truncated to actual loss (quota exhausted or temporary storage failure).
    pub fn page(&self, args: &Value) -> Result<Value, String> {
        if !args.is_object() || args.get("path").is_some() {
            return Err("Expected task log arguments without a path".into());
        }
        let number = |key: &str, default| match args.get(key) {
            None => Ok(default),
            Some(v) => v.as_u64().ok_or_else(|| format!("Invalid {key}")),
        };
        let offset = number("offset", 0)?;
        let length = number("length", PREVIEW as u64)?;
        if offset > self.stored as u64 || !(1..=65536).contains(&length) {
            return Err("Offset outside stored log or length outside 1..65536".into());
        }
        let needle = match args.get("search") {
            None => None,
            Some(Value::String(s)) if (1..=4096).contains(&s.len()) => Some(s),
            _ => return Err("Search must contain 1..4096 bytes".into()),
        };

        let base = (offset as usize).saturating_sub(3);
        let limit = if needle.is_some() {
            self.stored
        } else {
            self.stored.min(offset as usize + length as usize + 3)
        };
        let data = self.range(base, limit)?;
        let mut start = boundary(&data, offset as usize - base);
        let matched = if let Some(s) = needle {
            let literal =
                regex::bytes::Regex::new(&regex::escape(s)).map_err(|_| "Invalid search")?;
            let hit = literal.find_at(&data, start);
            start = hit.map_or(data.len(), |m| m.start());
            Some(hit.is_some())
        } else {
            None
        };
        let mut end = boundary(&data, data.len().min(start + length as usize));
        // A small page must still advance by at least one complete character.
        if end == start && start < data.len() {
            end += 1;
            while boundary(&data, end) == start {
                end += 1;
            }
        }
        Ok(json!({
            "text": String::from_utf8_lossy(&data[start..end]),
            "offset": base + start, "next_offset": base + end,
            "has_more": base + end < self.stored, "matched": matched,
            "total_bytes": self.total, "stored_bytes": self.stored,
            "truncated": self.total > self.stored as u64
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_ansi_and_independent_streams() {
        let mut out = Log::default();
        let mut err = Log::default();
        assert!(out.is_empty());
        let data = "\x1b[31m红\x1b[0m \x1b]8;;https://example.org\x1b\\link\x1b]8;;\x07\n";
        for b in data.as_bytes() {
            out.push(&[*b]);
        }
        err.push(b"error");
        assert_eq!(out.text(), "红 link\n");
        assert_eq!(clean(data), out.text());
        assert_eq!(err.text(), "error");
        assert!(!out.cut());
    }

    #[test]
    fn spill_search_and_read_while_appending() {
        let mut log = Log::default();
        log.push(&vec![b'a'; PREVIEW - 1]);
        assert!(log.spill.is_none());
        log.push(b".*more");
        assert!(log.cut());
        assert!(log.text().len() <= PREVIEW);
        assert!(log.text().ends_with(".*more"));
        let page = log.page(&json!({"search":".*", "length": 3})).unwrap();
        assert_eq!(page["offset"], PREVIEW - 1);
        assert_eq!(page["matched"], true);
        assert_eq!(page["text"], ".*m");
        assert_eq!(page["has_more"], true);
        assert_eq!(page["truncated"], false);
        let mid = log.page(&json!({"offset": PREVIEW, "length": 1})).unwrap();
        assert_eq!(mid["text"], "*");
        log.push(b" data");
        let rest = log.page(&json!({"offset":page["next_offset"]})).unwrap();
        assert_eq!(rest["text"], "ore data");
        let miss = log.page(&json!({"search":"[abc]"})).unwrap();
        assert_eq!(miss["matched"], false);
        assert_eq!(miss["next_offset"], miss["stored_bytes"]);
    }

    #[test]
    fn unicode_paging_and_argument_limits() {
        let mut log = Log::default();
        log.push("A😀你".as_bytes());
        let p = log.page(&json!({"offset": 3, "length": 1})).unwrap();
        assert_eq!(p["offset"], 1);
        assert_eq!(p["text"], "😀");
        assert_eq!(p["next_offset"], 5);
        let p = log.page(&json!({"offset": 5, "length": 1})).unwrap();
        assert_eq!(p["text"], "你");
        assert_eq!(p["has_more"], false);
        for bad in [
            json!({"offset":-1}),
            json!({"offset":9}),
            json!({"length":0}),
            json!({"length":65537}),
            json!({"search":""}),
            json!({"search":"a".repeat(4097)}),
            json!({"path":"other.log"}),
        ] {
            assert!(log.page(&bad).is_err());
        }
    }

    #[test]
    fn quota_preserves_preview_tail_and_flags_missing_bytes() {
        let mut log = Log::default();
        log.push(&vec![b'x'; LIMIT + 1]);
        log.push(b"end");
        assert!(log.text().ends_with("end"));
        let p = log.page(&json!({"offset": LIMIT - 1})).unwrap();
        assert_eq!(p["text"], "x");
        assert_eq!(p["truncated"], true);
        assert_eq!(p["stored_bytes"], LIMIT);
        assert_eq!(p["total_bytes"], LIMIT + 4);
        assert_eq!(p["has_more"], false);
    }
}
