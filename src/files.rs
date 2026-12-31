//! Bounded local UTF-8 reads, directory inspection, and line-oriented searches.
#[path = "memory.rs"]
mod memory;

use crate::editor::ReadVersion;
use regex::RegexSet;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

const FILE_LIMIT: u64 = 4 << 20;
const TEXT_LIMIT: usize = 32768;
const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x00200000;
const CREATE_NO_WINDOW: u32 = 0x08000000;
type Res<T> = Result<T, String>;

fn err(e: std::io::Error) -> String {
    e.to_string()
}
fn clip(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}
fn number(v: &Value, key: &str, default: usize, min: usize, max: usize) -> Res<usize> {
    match v.get(key) {
        None => Ok(default),
        Some(x) => x
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("Invalid {key}")),
    }
}
fn boolean(v: &Value, key: &str, default: bool) -> Res<bool> {
    v.get(key).map_or(Ok(default), |x| {
        x.as_bool().ok_or_else(|| format!("Invalid {key}"))
    })
}
fn array<'a>(v: &'a Value, key: &str, max: usize) -> Res<&'a [Value]> {
    match v.get(key) {
        None => Ok(&[]),
        Some(x) => x
            .as_array()
            .filter(|a| a.len() <= max)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("Expected at most {max} {key}")),
    }
}
fn strings<'a>(v: &'a Value, key: &str, max: usize) -> Res<Vec<&'a str>> {
    array(v, key, max)?
        .iter()
        .map(|x| x.as_str().ok_or_else(|| format!("Invalid {key}")))
        .collect()
}

pub(crate) fn excluded(part: &str, root: bool) -> bool {
    let n = part.to_lowercase();
    match n.as_str() {
        ".git" | ".svn" | ".hg" | ".venv" | "node_modules" | "__pycache__" | ".godot"
        | "target" => !root,
        "auth.json" | "settings_config" | ".claude.json" | ".npmrc" | ".netrc"
        | ".git-credentials" | "id_rsa" | "id_ed25519" | ".aws" | ".ssh" | ".gnupg" | ".codex"
        | ".claude" | ".cc-switch" | ".gemini" => true,
        _ => {
            [".env", ".credentials", "credentials."]
                .iter()
                .any(|s| n.starts_with(*s))
                || [".key", ".pem", ".pfx", ".p12"]
                    .iter()
                    .any(|s| n.ends_with(*s))
        }
    }
}
pub(crate) fn invalid(part: &str) -> bool {
    if part.ends_with([' ', '.']) || part.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c)) {
        return true;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|s| {
        matches!(
            stem.strip_prefix(*s),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    })
}
fn drive(path: &Path, verbatim: bool) -> bool {
    matches!(path.components().next(),Some(Component::Prefix(p))
        if matches!(p.kind(),Prefix::Disk(_)) || (verbatim && matches!(p.kind(),Prefix::VerbatimDisk(_))))
        && path.is_absolute()
}
/// Prefer a canonical path when the caller already verified the directory.
pub(crate) fn memory_protected(path: &Path) -> bool {
    if crate::installation::get().memory_roots.is_empty() {
        return false;
    }
    if memory::protected(path) {
        return true;
    }
    if matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::VerbatimDisk(_)))
    {
        return false;
    }
    path.canonicalize().is_ok_and(|p| memory::protected(&p))
}

pub(crate) fn local_root(cwd: &str) -> Res<PathBuf> {
    let p = Path::new(cwd);
    if !drive(p, false) || !p.is_dir() {
        return Err("cwd must be an existing local drive directory".into());
    }
    let root = p.canonicalize().map_err(err)?;
    if !drive(&root, true)
        || memory::protected(&root)
        || root
            .components()
            .any(|c| excluded(&c.as_os_str().to_string_lossy(), true))
    {
        return Err("Private or remote root".into());
    }
    Ok(root)
}
fn checked(root: &Path, name: &str) -> io::Result<PathBuf> {
    if name.starts_with(['\\', '/']) || name.contains([':', '\0']) {
        return Err(io::Error::other("Expected relative file path"));
    }
    // A missing ancestor must not mask a forbidden component further down.
    let parts = name
        .split(['\\', '/'])
        .filter(|s| !s.is_empty() && *s != ".");
    if parts.clone().any(|s| invalid(s) || excluded(s, false)) {
        return Err(io::Error::other("Excluded path"));
    }
    let mut path = root.to_owned();
    for part in parts {
        path.push(part);
        let meta = path.symlink_metadata().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                // Check the existing prefix too, including Windows short aliases.
                if let Err(denied) = verify_real(root, path.parent().unwrap_or(root)) {
                    return denied;
                }
            }
            e
        })?;
        if meta.file_attributes() & REPARSE != 0 {
            return Err(io::Error::other("No links or junctions"));
        }
    }
    verify_real(root, &path)?;
    Ok(path)
}

fn verify_real(root: &Path, path: &Path) -> io::Result<()> {
    let real = path.canonicalize()?;
    if memory::protected(&real) && !memory::protected(root) {
        return Err(io::Error::other("Use the configured memory root as cwd"));
    }
    let rel = real
        .strip_prefix(root)
        .map_err(|_| io::Error::other("Outside project"))?;
    if rel
        .components()
        .any(|c| excluded(&c.as_os_str().to_string_lossy(), false))
    {
        return Err(io::Error::other("Excluded path"));
    }
    Ok(())
}
fn relative(root: &Path, path: &Path) -> Res<String> {
    let r = path.strip_prefix(root).map_err(|_| "Outside project")?;
    if r.as_os_str().is_empty() {
        return Ok(".".into());
    }
    Ok(r.to_str()
        .ok_or("Cannot represent path as UTF-8")?
        .replace('\\', "/"))
}

fn read_text(path: &Path, size: u64) -> Res<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .map_err(err)?;
    let info = f.metadata().map_err(err)?;
    if !info.is_file()
        || info.file_attributes() & REPARSE != 0
        || info.len() > size
        || size > FILE_LIMIT
    {
        return Err("Not a file or exceeds 4 MiB".into());
    }
    decode_file(f, size)
}

// Resolve parent components without opening the final file twice. Validate
// the actual read handle before consuming any bytes, including short aliases.
fn open_range(root: &Path, name: &str, memory_read: bool) -> Res<(fs::File, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let (dir, leaf) = name.rsplit_once(['/', '\\']).unwrap_or(("", name));
    if name.starts_with(['/', '\\']) || leaf.is_empty() || invalid(leaf) || excluded(leaf, false) {
        return Err("Excluded path".into());
    }
    if memory_read {
        memory::check_name(root, name)?;
    }
    let parent = if dir.is_empty() {
        root.to_owned()
    } else {
        checked(root, dir).map_err(err)?
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(parent.join(leaf))
        .map_err(err)?;
    let meta = file.metadata().map_err(err)?;
    if !meta.is_file() || meta.file_attributes() & REPARSE != 0 || meta.len() > FILE_LIMIT {
        return Err("Not a regular file or exceeds 4 MiB".into());
    }
    let mut buf = vec![0u16; 32768];
    // SAFETY: the file owns this handle and the buffer covers the given length.
    let n = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err("Cannot verify final path".into());
    }
    let real = String::from_utf16(&buf[..n]).map_err(|_| "Invalid path")?;
    let relative = Path::new(&real)
        .strip_prefix(root)
        .map_err(|_| "Outside project")?;
    if relative
        .components()
        .any(|c| excluded(&c.as_os_str().to_string_lossy(), false))
    {
        return Err("Excluded path".into());
    }
    if memory_read {
        memory::verify(&file, name, relative)?;
    } else if memory::protected(Path::new(&real)) {
        return Err("Use the configured memory root as cwd".into());
    }
    Ok((file, meta.len()))
}

// Bounded fanout shared by all clients of this process. Preserve caller order.
fn parallel<T: Sync, V: Send>(items: &[T], f: impl Fn(&T) -> V + Sync) -> Vec<V> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static EXTRA: AtomicUsize = AtomicUsize::new(0);
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) {
            EXTRA.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let mut result = Vec::with_capacity(items.len());
    let f = &f;
    thread::scope(|scope| {
        let mut jobs = Vec::new();
        let mut pending = items;
        while pending.len() > 1 && jobs.len() < 11 {
            if EXTRA
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < 12).then_some(n + 1)
                })
                .is_err()
            {
                break;
            }
            let permit = Permit;
            let count = pending.len().div_ceil(12 - jobs.len());
            let (chunk, tail) = pending.split_at(count);
            let task = thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = permit;
                chunk.iter().map(f).collect::<Vec<_>>()
            });
            match task {
                Ok(t) => jobs.push(t),
                Err(_) => break,
            }
            pending = tail;
        }
        let tail = pending.iter().map(f).collect::<Vec<_>>();
        for task in jobs {
            result.extend(task.join().expect("read worker failed"));
        }
        result.extend(tail);
    });
    result
}

fn decode_file(f: impl Read, size: u64) -> Res<String> {
    decode_range(f, size, false).map(|(text, _, _)| text)
}

fn decode_range(f: impl Read, size: u64, capture: bool) -> Res<(String, Vec<u8>, bool)> {
    let mut bytes = Vec::with_capacity(size as usize);
    f.take(size + 1).read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() as u64 != size || bytes.contains(&0) {
        return Err("Binary or oversized file".into());
    }
    let raw = if capture { bytes.clone() } else { Vec::new() };
    if bytes.starts_with(b"\xef\xbb\xbf") {
        bytes.drain(..3);
    }
    let text = String::from_utf8(bytes).map_err(|_| "Invalid UTF-8")?;
    if !text.contains('\r') {
        return Ok((text, raw, false));
    }
    let mixed = crate::editor::mixed_eol(text.as_bytes());
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    Ok((normalized, raw, mixed))
}
fn range(text: &str, start: usize, end: usize) -> &str {
    if start == 1 && end == usize::MAX {
        return text;
    }
    let mut lines = text.match_indices('\n');
    let offset = if start == 1 {
        0
    } else {
        match lines.nth(start - 2) {
            Some((i, _)) => i + 1,
            None => return "",
        }
    };
    let stop = if end == usize::MAX {
        text.len()
    } else {
        lines.nth(end - start).map_or(text.len(), |(i, _)| i + 1)
    };
    &text[offset..stop]
}

struct Output {
    result: Value,
    left: usize,
    cut: bool,
    skipped: usize,
    missing: Vec<Value>,
}
impl Output {
    fn present<T>(&mut self, field: &str, name: &str, item: io::Result<T>) -> Res<Option<T>> {
        match item {
            Ok(value) => Ok(Some(value)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.missing.push(json!({
                    "field":field,"path":clip(name, 1024),"error":"Not found"
                }));
                self.skipped += 1;
                Ok(None)
            }
            Err(e) => Err(err(e)),
        }
    }
    fn read(
        &mut self,
        root: &Path,
        items: &[Value],
        memory_read: bool,
        version_root: Option<&Path>,
    ) -> Res<Option<ReadVersion>> {
        let mut names = Vec::new();
        for item in items {
            let name = item["path"]
                .as_str()
                .filter(|s| !s.is_empty() && s.chars().count() <= 1024)
                .ok_or("Invalid file path")?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let opened = parallel(&names, |&name| open_range(root, name, memory_read));
        let mut version = version_root.and_then(|cwd| ReadVersion::new(cwd, &names, &opened));
        let capture = version.is_some();
        // Prefetch only when the entire input fits below even the output limit.
        // Large files stay on the ordered path with the full byte budget.
        let small =
            opened.iter().flatten().map(|(_, size)| *size).sum::<u64>() <= TEXT_LIMIT as u64;
        let mut ready = HashMap::new();
        if small && opened.len() > 1 {
            let decoded = parallel(&opened, |row| {
                row.as_ref()
                    .ok()
                    .map(|(file, size)| decode_range(file, *size, capture))
            });
            for (&name, data) in names.iter().zip(decoded) {
                if let Some(text) = data {
                    ready.insert(name, text);
                }
            }
        }
        let mut handles: HashMap<_, _> = names.into_iter().zip(opened).collect();
        let mut cache = HashMap::new();
        let (mut total, mut errors) = (0u64, 0);
        let mut rows = Vec::new();
        for item in items {
            if self.left == 0 {
                self.cut = true;
                break;
            }
            let name = item["path"]
                .as_str()
                .filter(|s| !s.is_empty() && s.chars().count() <= 1024)
                .ok_or("Invalid file path")?;
            if item
                .as_object()
                .unwrap()
                .keys()
                .any(|k| !matches!(k.as_str(), "path" | "start" | "end"))
            {
                return Err("Unsupported range field".into());
            }
            let start = number(item, "start", 1, 1, usize::MAX)?;
            let end = if item["end"].is_null() {
                usize::MAX
            } else {
                number(item, "end", usize::MAX, 1, usize::MAX)?
            };
            let row = (|| -> Res<Value> {
                if end < start {
                    return Err("Inverted range".into());
                }
                if !cache.contains_key(name) {
                    let (file, size) = handles.remove(name).ok_or("Earlier range failed")??;
                    if total + size > 12 << 20 {
                        return Err("Batch input limit".into());
                    }
                    total += size;
                    let (text, raw, mixed) = ready
                        .remove(name)
                        .unwrap_or_else(|| decode_range(file, size, capture))?;
                    let stamp = version.as_mut().and_then(|v| v.record(name, raw));
                    let hint = version_root
                        .map(|_| crate::capability::read_hint(name, size, mixed, stamp));
                    cache.insert(name, (text, size, hint));
                }
                let (text, size, hint) = &cache[name];
                let slice = range(text, start, end);
                let shown = clip(slice, self.left);
                let cut = shown.len() < slice.len();
                self.cut |= cut;
                self.left -= shown.chars().count();
                let mut row =
                    json!({"path":name,"start":start,"size":size,"text":shown,"truncated":cut});
                if let Some(info) = hint {
                    row["editability"] = info.clone();
                }
                Ok(row)
            })();
            rows.push(row.unwrap_or_else(|e| {
                errors += 1;
                json!({"path":name,"start":start,"error":clip(&e,220)})
            }));
        }
        self.result["files"] = Value::Array(rows);
        if errors > 0 {
            self.result["exit_code"] = json!(1);
            self.result["stderr"] = json!(format!("{errors} range(s) failed"));
        }
        Ok(version)
    }
    fn snippet(&mut self, s: &str) -> String {
        let v = clip(s, self.left.min(800));
        self.left = self.left.saturating_sub(v.chars().count() + 1);
        self.cut |= v.len() < s.len();
        v.to_string()
    }
    fn hit(
        &mut self,
        opt: &Search,
        path: &str,
        lines: &[&str],
        i: usize,
        hits: &mut Vec<Value>,
    ) -> bool {
        self.left = self.left.saturating_sub(path.chars().count() + 16);
        if hits.len() >= opt.max_hits || self.left == 0 {
            self.cut = true;
            return false;
        }
        let mut hit = json!({"path":path,"line":i+1,"text":self.snippet(lines[i])});
        if opt.context > 0 {
            hit["before"] = json!(lines[i.saturating_sub(opt.context)..i]
                .iter()
                .map(|s| self.snippet(s))
                .collect::<Vec<_>>());
            hit["after"] = json!(lines[i + 1..(i + 1 + opt.context).min(lines.len())]
                .iter()
                .map(|s| self.snippet(s))
                .collect::<Vec<_>>());
        }
        hits.push(hit);
        true
    }
}

// Windows fnmatch semantics: '*' may span separators, and globs also test the basename.
fn glob(g: &str) -> String {
    let a: Vec<_> = g.chars().collect();
    let mut s = String::from(r"(?is)\A");
    let mut i = 0;
    while i < a.len() {
        match a[i] {
            '*' => s.push_str(".*"),
            '?' => s.push('.'),
            '\\' | '/' => s.push('/'),
            '[' => {
                let mut start = i + 1;
                let neg = a.get(start) == Some(&'!');
                if neg {
                    start += 1
                }
                let probe = start + usize::from(a.get(start) == Some(&']'));
                if let Some(close) = (probe..a.len()).find(|&j| a[j] == ']') {
                    s.push('[');
                    if neg {
                        s.push('^')
                    }
                    for (k, c) in a[start..close].iter().enumerate() {
                        if *c == '-' && k > 0 && start + k + 1 < close {
                            s.push('-')
                        } else {
                            s.push_str(&regex::escape(&c.to_string()))
                        }
                    }
                    s.push(']');
                    i = close;
                } else {
                    s.push_str(r"\[")
                }
            }
            c => s.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    s.push_str(r"\z");
    s
}
fn metadata(root: &Path, p: &Path, m: &Metadata) -> Res<Value> {
    let ms = m
        .modified()
        .map_err(err)?
        .duration_since(UNIX_EPOCH)
        .map(|x| x.as_millis() as i64)
        .unwrap_or_else(|e| -(e.duration().as_millis() as i64));
    Ok(
        json!({"path":relative(root,p)?,"kind":if m.is_dir(){"dir"}else{"file"},
        "size":m.is_file().then(||m.len()),"mtime_ms":ms}),
    )
}
fn list(
    root: &Path,
    paths: &[&str],
    dirs: &[&str],
    g: &RegexSet,
    max: usize,
    compact: bool,
    out: &mut Output,
) -> Res<()> {
    let mut stats = Vec::new();
    let mut entries = Vec::new();
    for path in paths {
        let item = checked(root, path).and_then(|p| p.metadata().map(|m| (p, m)));
        if let Some((p, m)) = out.present("paths", path, item)? {
            stats.push(metadata(root, &p, &m)?);
        }
    }
    let mut folders = Vec::new();
    for name in dirs {
        let item = checked(root, name).and_then(fs::read_dir);
        if let Some(folder) = out.present("dirs", name, item)? {
            folders.push(folder);
        }
    }
    let mut seen = 0;
    'outer: for folder in folders {
        for entry in folder {
            seen += 1;
            if seen > 25000 {
                out.cut = true;
                break 'outer;
            }
            let entry = entry.map_err(err)?;
            let n = entry
                .file_name()
                .into_string()
                .map_err(|_| "Invalid entry name")?;
            if n.starts_with('.') || excluded(&n, false) {
                continue;
            }
            let path = entry.path();
            if memory::protected(&path) {
                continue;
            }
            if !g.is_match(&n) && !g.is_match(&relative(root, &path)?) {
                continue;
            }
            let m = entry.metadata().map_err(err)?;
            if m.file_attributes() & REPARSE != 0 {
                continue;
            }
            if entries.len() >= max {
                out.cut = true;
                break 'outer;
            }
            entries.push(if compact {
                let mut name = relative(root, &path)?;
                if m.is_dir() {
                    name.push('/');
                }
                Value::String(name)
            } else {
                metadata(root, &path, &m)?
            });
        }
    }
    out.result["stats"] = Value::Array(stats);
    out.result["entries"] = Value::Array(entries);
    Ok(())
}

struct Search<'a> {
    patterns: Vec<&'a str>,
    globs: RegexSet,
    regex: bool,
    sensitive: bool,
    max_hits: usize,
    context: usize,
    deadline: Instant,
}
impl Search<'_> {
    // Share the validated, newline-normalized buffer and the hit/context mapper
    // with rg. Leave byte-mode flags, file anchors, newline escapes and parser
    // diagnostics to rg rather than interpreting them as independent line regexes.
    fn inline_numbers(&self, data: &[u8]) -> Option<Vec<usize>> {
        if data.len() > 2 << 20
            || self.patterns.iter().any(|p| {
                p.contains(['\n', '\r'])
                    || p.contains("(?")
                    || [r"\A", r"\z", r"\n", r"\x", r"\u", r"\U"]
                        .iter()
                        .any(|escape| p.contains(*escape))
            })
        {
            return None;
        }
        let text = std::str::from_utf8(data).ok()?;
        let set = regex::RegexSetBuilder::new(&self.patterns)
            .case_insensitive(!self.sensitive)
            .size_limit(512 << 10)
            .build()
            .ok()?;
        let mut hits = Vec::new();
        for (i, line) in text.split_terminator('\n').enumerate() {
            if line.len() > 64 << 10 || (i % 256 == 0 && Instant::now() >= self.deadline) {
                return None;
            }
            if set.is_match(line) {
                hits.push(i + 1);
                if hits.len() > self.max_hits {
                    break;
                }
            }
        }
        Some(hits)
    }

    fn numbers(&self, data: Vec<u8>) -> Res<(Vec<u8>, Vec<usize>)> {
        let rg = PathBuf::from(env::var_os("USERPROFILE").ok_or("Missing user profile")?)
            .join("AppData/Local/Microsoft/WinGet/Links/rg.exe");
        if !drive(&rg, false) || !rg.is_file() {
            return Err("Configured WinGet rg.exe missing".into());
        }
        let mut cmd = Command::new(rg);
        cmd.args([
            "--no-config",
            "--no-heading",
            "--color=never",
            "--no-filename",
            "-n",
            "--encoding=none",
            "-M",
            "1",
            "-m",
        ])
        .arg((self.max_hits + 1).to_string())
        .arg(if self.sensitive { "-s" } else { "-i" });
        for pat in &self.patterns {
            if pat.contains(r"\A") || pat.contains(r"\z") || pat.contains(['\n', '\r']) {
                return Err("Line regex only. Use ^ and $ instead of file anchors".into());
            }
            cmd.arg("-e").arg(pat);
        }
        // Never search by filename with rg. Only validated text is passed via stdin.
        let mut child = cmd
            .arg("-")
            .env_clear()
            .env(
                "SystemRoot",
                env::var_os("SystemRoot").ok_or("No SystemRoot")?,
            )
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(err)?;
        let mut input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        fn drain(mut reader: impl Read) -> std::io::Result<Vec<u8>> {
            let mut b = Vec::new();
            reader.by_ref().take(65536).read_to_end(&mut b)?;
            std::io::copy(&mut reader, &mut std::io::sink())?;
            Ok(b)
        }
        let writer = thread::spawn(move || {
            let result = input.write_all(&data);
            (data, result)
        });
        let reader = thread::spawn(move || drain(stdout));
        let errors = thread::spawn(move || drain(stderr));
        let deadline = self
            .deadline
            .max(Instant::now() + Duration::from_millis(10));
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
                other => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(other
                        .err()
                        .map(err)
                        .unwrap_or_else(|| "ripgrep search deadline exceeded".into()));
                }
            }
        };
        let (data, input) = writer.join().map_err(|_| "ripgrep input failed")?;
        let output = reader
            .join()
            .map_err(|_| "ripgrep output failed")?
            .map_err(err)?;
        let error = errors
            .join()
            .map_err(|_| "ripgrep error stream failed")?
            .map_err(err)?;
        if !matches!(status?.code(), Some(0 | 1)) || !error.is_empty() {
            return Err(format!(
                "ripgrep: {}",
                clip(&String::from_utf8_lossy(&error), 220)
            ));
        }
        // rg can close stdin early at the match cap.
        if let Err(e) = input {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(err(e));
            }
        }
        let mut numbers = Vec::new();
        for row in output.split(|&b| b == b'\n').filter(|r| !r.is_empty()) {
            let i = row
                .iter()
                .position(|&b| b == b':')
                .ok_or("Unexpected ripgrep output")?;
            let n = std::str::from_utf8(&row[..i])
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|&n| n > 0)
                .ok_or("Unexpected ripgrep line number")?;
            numbers.push(n);
        }
        Ok((data, numbers))
    }

    fn run(&self, root: &Path, start: PathBuf, scopes: &[PathBuf], out: &mut Output) -> Res<()> {
        if !start.is_dir() {
            return Err("Expected search directory".into());
        }
        out.result["engine"] = json!(if self.regex { "rg" } else { "literal" });
        out.result["matches"] = json!([]);
        out.result["scanned"] = json!(0);
        if out.left == 0 {
            out.cut = true;
            return Ok(());
        }
        let mut stack = vec![start];
        let mut hits = Vec::new();
        let (mut seen, mut scanned, mut size) = (0usize, 0usize, 0u64);
        let mut data = Vec::new();
        let mut docs = Vec::<(String, usize, usize, usize)>::new();
        let mut line_no = 1usize;
        let fold = |s: &str| s.to_lowercase().replace('ß', "ss").replace('ς', "σ");
        let folded: Vec<_> = if self.sensitive || self.regex {
            vec![]
        } else {
            self.patterns.iter().map(|s| fold(s)).collect()
        };
        let matches = |s: &str| {
            if self.sensitive {
                self.patterns.iter().any(|p| s.contains(*p))
            } else {
                let x = fold(s);
                folded.iter().any(|p| x.contains(p.as_str()))
            }
        };
        'scan: while let Some(folder) = stack.pop() {
            for entry in fs::read_dir(folder).map_err(err)? {
                seen += 1;
                if seen > 25000 || Instant::now() > self.deadline {
                    out.cut = true;
                    break 'scan;
                }
                let entry = entry.map_err(err)?;
                let Ok(name) = entry.file_name().into_string() else {
                    out.skipped += 1;
                    continue;
                };
                if name.starts_with('.') || excluded(&name, false) {
                    continue;
                }
                let Ok(info) = entry.metadata() else {
                    out.skipped += 1;
                    continue;
                };
                if info.file_attributes() & REPARSE != 0 {
                    continue;
                }
                let p = entry.path();
                if !scopes.is_empty()
                    && !scopes
                        .iter()
                        .any(|s| p.starts_with(s) || (info.is_dir() && s.starts_with(&p)))
                {
                    continue;
                }
                if info.is_dir() {
                    if !memory::protected(&p) {
                        stack.push(p);
                    }
                    continue;
                }
                let path = relative(root, &p)?;
                if !self.globs.is_match(&name) && !self.globs.is_match(&path) {
                    continue;
                }
                if !info.is_file() || info.len() > FILE_LIMIT {
                    out.skipped += 1;
                    continue;
                }
                size += info.len();
                if size > 64 << 20 || scanned >= 5000 {
                    out.cut = true;
                    break 'scan;
                }
                let Ok(text) = read_text(&p, info.len()) else {
                    out.skipped += 1;
                    continue;
                };
                scanned += 1;
                if text.is_empty() {
                    continue;
                }
                if self.regex {
                    let begin = data.len();
                    data.extend_from_slice(text.as_bytes());
                    if !text.ends_with('\n') {
                        data.push(b'\n')
                    }
                    docs.push((path, begin, data.len(), line_no));
                    line_no += data[begin..].iter().filter(|&&b| b == b'\n').count();
                } else if matches(&text) {
                    let lines: Vec<_> = text
                        .split_terminator([
                            '\n', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}',
                            '\u{2029}',
                        ])
                        .collect();
                    for (i, line) in lines.iter().enumerate() {
                        if i % 1024 == 0 && Instant::now() > self.deadline {
                            out.cut = true;
                            break 'scan;
                        }
                        if matches(line) && !out.hit(self, &path, &lines, i, &mut hits) {
                            break 'scan;
                        }
                    }
                }
            }
        }
        if self.regex {
            let (data, numbers) = if let Some(numbers) = self.inline_numbers(&data) {
                out.result["engine"] = json!("regex");
                (data, numbers)
            } else {
                self.numbers(data)?
            };
            let mut previous = usize::MAX;
            let mut lines = Vec::new();
            for n in numbers {
                if n >= line_no {
                    return Err("Unexpected search line number".into());
                }
                let index = docs.partition_point(|d| d.3 <= n) - 1;
                let (path, begin, end, first) = &docs[index];
                if previous != index {
                    lines = std::str::from_utf8(&data[*begin..*end - 1])
                        .map_err(|_| "Invalid document")?
                        .split('\n')
                        .collect();
                    previous = index;
                }
                if !out.hit(self, path, &lines, n - *first, &mut hits) {
                    break;
                }
            }
        }
        out.result["scanned"] = json!(scanned);
        out.result["matches"] = Value::Array(hits);
        Ok(())
    }
}

fn run(tool: &str, args: &Value, direct: bool) -> Res<Value> {
    let files = array(args, "files", 32)?;
    let paths = strings(args, "paths", 32)?;
    let dirs = strings(args, "dirs", 16)?;
    let patterns = strings(args, "patterns", 16)?;
    let globs = if args.get("globs").is_none() {
        vec!["*"]
    } else {
        strings(args, "globs", 16)?
    };
    let regex = boolean(args, "regex", false)?;
    let compact = boolean(args, "compact", false)?;
    let context = number(args, "context", 0, 0, 10)?;
    let max_hits = number(args, "max_hits", 80, 1, 300)?;
    let max_entries = number(args, "max_entries", 100, 1, 300)?;
    let sensitive = boolean(args, "case_sensitive", true)?;
    if tool == "read_files"
        && (files.is_empty() || !(paths.is_empty() && dirs.is_empty() && patterns.is_empty()))
    {
        return Err("Expected 1..32 ranges".into());
    }
    if tool == "search_files" && (patterns.is_empty() || !(files.is_empty() && dirs.is_empty())) {
        return Err("Expected search patterns".into());
    }
    if patterns.is_empty()
        && (regex || context != 0 || (files.is_empty() && paths.is_empty() && dirs.is_empty()))
    {
        return Err("Provide files, paths, dirs or search patterns".into());
    }
    if globs.is_empty()
        || globs
            .iter()
            .chain(&patterns)
            .any(|s| s.is_empty() || s.chars().count() > 256 || s.contains('\0'))
    {
        return Err("Invalid glob or pattern".into());
    }
    let cwd = args["cwd"].as_str().ok_or("Missing cwd")?;
    let memory_root = memory::resolve(Path::new(cwd), &crate::installation::get().memory_roots)?;
    let memory_read = memory_root.is_some();
    let root = if let Some(root) = memory_root {
        if !direct
            || !matches!(tool, "read_files" | "inspect_files")
            || files.is_empty()
            || !paths.is_empty()
            || !dirs.is_empty()
            || !patterns.is_empty()
            || args.get("base").is_some()
        {
            return Err(
                "Memory supports only direct read_files or inspect_files with files".into(),
            );
        }
        root
    } else {
        local_root(cwd)?
    };
    let mut out = Output {
        result: json!({"mode":"direct","exit_code":0,"stderr":""}),
        left: number(args, "max_chars", TEXT_LIMIT, 8, 1048576)?.min(TEXT_LIMIT),
        cut: false,
        skipped: 0,
        missing: Vec::new(),
    };
    let mut version = None;
    if !files.is_empty() {
        let version_root = (direct && !memory_read).then_some(Path::new(cwd));
        version = out.read(&root, files, memory_read, version_root)?;
    }
    if !paths.is_empty() || !dirs.is_empty() || !patterns.is_empty() {
        let globs = RegexSet::new(globs.iter().map(|s| glob(s))).map_err(|_| "Invalid glob")?;
        if tool != "search_files" && (!paths.is_empty() || !dirs.is_empty()) {
            list(&root, &paths, &dirs, &globs, max_entries, compact, &mut out)?;
        }
        if !patterns.is_empty() {
            let opt = Search {
                patterns,
                globs,
                regex,
                sensitive,
                max_hits,
                context,
                deadline: Instant::now() + Duration::from_secs(4),
            };
            let base = args
                .get("base")
                .map_or(Ok("."), |v| v.as_str().ok_or("Invalid search directory"))?;
            let start = checked(&root, base);
            let start = if tool == "inspect_files" {
                out.present("base", base, start)?
            } else {
                Some(start.map_err(err)?)
            };
            if let Some(start) = start {
                let mut scopes = Vec::new();
                if tool == "search_files" {
                    for name in &paths {
                        let path = checked(&root, name).map_err(err)?;
                        scopes.push(path.canonicalize().map_err(err)?);
                    }
                }
                opt.run(&root, start, &scopes, &mut out)?;
            }
        }
    }
    if !out.missing.is_empty() {
        let mut message = out.result["stderr"].as_str().unwrap_or_default().to_owned();
        if !message.is_empty() {
            message.push_str("; ");
        }
        message.push_str(&format!("{} missing path(s)", out.missing.len()));
        out.result["stderr"] = Value::String(message);
        out.result["exit_code"] = json!(1);
        out.result["partial"] = json!(true);
        out.result["errors"] = Value::Array(out.missing);
    }
    out.result["truncated"] = json!(out.cut);
    out.result["skipped"] = json!(out.skipped);
    if let Some(v) = version {
        if !out.cut && out.skipped == 0 && out.result["exit_code"] == 0 {
            v.attach(&mut out.result);
        }
    }
    Ok(out.result)
}

pub fn dispatch_versioned(tool: &str, args: &Value) -> Res<Value> {
    respond(tool, args, true)
}

pub fn dispatch(tool: &str, args: &Value) -> Res<Value> {
    respond(tool, args, false)
}

fn respond(tool: &str, args: &Value, direct: bool) -> Res<Value> {
    if !matches!(tool, "read_files" | "search_files" | "inspect_files") {
        return Err("Unknown file tool".into());
    }
    let start = Instant::now();
    let mut out=run(tool,args,direct).unwrap_or_else(|e|json!({
        "mode":"direct","exit_code":-1,"stderr":clip(&e,300),"stdout":"","truncated":false,"skipped":0
    }));
    out["elapsed_ms"] = json!((start.elapsed().as_secs_f64() * 1e5).round() / 100.);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_regex_preserves_line_numbers_and_overflow_hit() {
        let mut search = Search {
            patterns: vec![r"^pub\s+fn ", r"fn \w+$", "^$"],
            globs: RegexSet::empty(),
            regex: true,
            sensitive: false,
            max_hits: 2,
            context: 1,
            deadline: Instant::now() + Duration::from_secs(4),
        };
        let buffer = "first\nPUB FN 函数\n\nfn ok\nfn extra\n".as_bytes();
        // Multiple alternatives can match one line, but that line counts once.
        assert_eq!(search.inline_numbers(buffer), Some(vec![2, 3, 4]));
        search.sensitive = true;
        assert_eq!(search.inline_numbers(buffer), Some(vec![3, 4, 5]));
        assert_eq!(search.inline_numbers(b"\n"), Some(vec![1]));
        assert_eq!(search.inline_numbers(b""), Some(vec![]));

        for pat in [r"\Astart", r"end\z", "a\nb", r"\n", r"\x0a", "(?-u:.)", "["] {
            search.patterns = vec![pat];
            assert_eq!(search.inline_numbers(buffer), None);
        }
        search.patterns = vec!["ok"];
        assert_eq!(search.inline_numbers(&vec![b'a'; (2 << 20) + 1]), None);
        search.deadline = Instant::now();
        assert_eq!(search.inline_numbers(buffer), None);
    }

    #[test]
    fn ordered_parallel_reads() {
        for n in [1, 2, 10, 12, 13, 32] {
            let items = (0..n).collect::<Vec<_>>();
            assert_eq!(parallel(&items, |v| *v), items);
        }
        assert!(decode_file(&b"a"[..], 2).is_err());
        let b = b"\xef\xbb\xbfA\r\nB";
        let (text, raw, mixed) = decode_range(&b[..], b.len() as u64, true).unwrap();
        assert!(!mixed);
        assert_eq!(text, "A\nB");
        assert_eq!(raw, b);
    }

    #[test]
    fn bounds_and_names() {
        for p in [
            "..",
            "abc.",
            "bad ",
            "con.txt",
            "nul",
            "COM¹.log",
            "foo:ads",
        ] {
            assert!(invalid(p), "{p}");
        }
        for p in [
            ".env.local",
            "secret.PEM",
            "auth.json",
            ".codex",
            "node_modules",
        ] {
            assert!(excluded(p, false));
        }
        assert_eq!(clip("头⚙尾", 2), "头⚙");
        let text = "一\n二\n三";
        assert_eq!(range(text, 2, 2), "二\n");
        assert_eq!(range(text, 3, usize::MAX), "三");
        assert_eq!(range(text, 4, 4), "");
    }

    #[test]
    fn windows_globs() {
        let set = RegexSet::new([glob(r"src\*.[tT]xt"), glob("[!b]?.RS")]).unwrap();
        assert!(set.is_match("src/中文.TXT"));
        assert!(set.is_match("aa.rs"));
        assert!(!set.is_match("ba.rs"));
    }

    #[test]
    fn missing_inputs_preserve_siblings() {
        let args = json!({
            "cwd":env!("CARGO_MANIFEST_DIR"),
            "files":[{"path":"Cargo.toml","end":1},{"path":"absent-file"}],
            "paths":["missing/child","Cargo.toml"],
            "dirs":["missing",".","src"],"globs":["Cargo.toml","files.rs"],
            "patterns":["fn checked("],"base":"src"
        });
        let out = dispatch("inspect_files", &args).unwrap();
        assert_eq!(out["exit_code"], 1);
        assert_eq!(out["partial"], true);
        assert_eq!(out["skipped"], 2);
        assert_eq!(out["truncated"], false);
        assert!(out["stderr"].as_str().unwrap().contains("1 range"));
        assert_eq!(out["errors"][0]["field"], "paths");
        assert_eq!(out["errors"][1]["path"], "missing");
        assert_eq!(out["files"][0]["text"], "[package]\n");
        assert_eq!(out["stats"][0]["path"], "Cargo.toml");
        assert_eq!(out["entries"][1]["path"], "src/files.rs");
        assert_eq!(out["matches"][0]["path"], "src/files.rs");

        let args = json!({"cwd":env!("CARGO_MANIFEST_DIR"),"base":"missing",
            "patterns":["package"],"paths":["Cargo.toml"]});
        let out = dispatch("inspect_files", &args).unwrap();
        assert_eq!(out["errors"][0]["field"], "base");
        assert!(out.get("matches").is_none());
        assert_eq!(out["stats"][0]["kind"], "file");
    }

    #[test]
    fn compact_listing_obeys_filters_limits_and_path_checks() {
        let mut args = json!({"cwd":env!("CARGO_MANIFEST_DIR"),"compact":true,
            "dirs":[".","src"],"globs":["src","files.rs"],"paths":["Cargo.toml"]});
        let out = dispatch("inspect_files", &args).unwrap();
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["entries"], json!(["src/", "src/files.rs"]));
        assert_eq!(out["stats"][0]["kind"], "file");
        args["max_entries"] = json!(1);
        let out = dispatch("inspect_files", &args).unwrap();
        assert_eq!(out["entries"], json!(["src/"]));
        assert_eq!(out["truncated"], true);
        for bad in ["../outside", "missing/.ssh", "missing/../src", "C:/"] {
            args["dirs"] = json!(["missing", bad]);
            let out = dispatch("inspect_files", &args).unwrap();
            assert_eq!(out["exit_code"], -1);
            assert!(out.get("stats").is_none());
        }
        args["dirs"] = json!(["."]);
        args["compact"] = json!("true");
        assert_eq!(dispatch("inspect_files", &args).unwrap()["exit_code"], -1);
    }

    #[test]
    fn mixed_and_partial() {
        let root = env::temp_dir().join(format!("pwsh-pool-{}-files-test", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("一.txt");
        fs::write(&path, b"\xef\xbb\xbfhead\r\nHello-123\r\ntail").unwrap();
        let args = json!({"cwd":root,"files":[{"path":"一.txt","start":2,"end":2},{"path":"../other"}],
                        "patterns":["hello-"],"context":1,"case_sensitive":false,"dirs":["."],"paths":["一.txt"]});
        let out = dispatch("inspect_files", &args).unwrap();
        assert_eq!(out["exit_code"], 1);
        assert_eq!(out["entries"][0]["path"], "一.txt");
        assert_eq!(out["files"][0]["text"], "Hello-123\n");
        assert_eq!(out["matches"][0]["line"], 2);
        assert_eq!(out["matches"][0]["before"][0], "head");
        assert_eq!(out["matches"][0]["after"][0], "tail");
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
