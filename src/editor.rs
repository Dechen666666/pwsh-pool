//! Version tokens belong to the stdio connection (one server process).
use crate::{policy, transaction};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use similar::TextDiff;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) const LIMIT: usize = 512 * 1024;
pub(crate) const BATCH: usize = 4 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(900);
const BOM: &[u8] = b"\xef\xbb\xbf";
type Before = BTreeMap<String, Option<Vec<u8>>>;
type After = BTreeMap<String, Vec<u8>>;
type Res<T> = Result<T, String>;

struct Snapshot {
    version: String,
    created: Instant,
    identity: String,
    before: Before,
    stamps: transaction::Stamps,
}

impl Snapshot {
    fn commit(&self, root: &Path, after: &After, preview: bool) -> Res<transaction::CommitOutcome> {
        transaction::commit(
            root,
            &self.identity,
            &self.before,
            &self.stamps,
            after,
            preview,
        )
    }
}
type Versions = VecDeque<Arc<Snapshot>>;
#[derive(Default)]
struct Sessions(VecDeque<(PathBuf, Versions)>);
static POOL: Mutex<Sessions> = Mutex::new(Sessions(VecDeque::new()));

// Opportunistic read tokens must not evict explicit edit_snapshot reservations.
// Keep at most 8 MiB of file data per root in this separate, four-root cache.
const READ_BUDGET: usize = 2 * BATCH;
const READ_PREFIX: &str = "r:";
static READ_POOL: Mutex<Sessions> = Mutex::new(Sessions(VecDeque::new()));

fn registry(version: &str) -> &'static Mutex<Sessions> {
    if version.starts_with(READ_PREFIX) {
        &READ_POOL
    } else {
        &POOL
    }
}

fn byte_count(before: &Before) -> usize {
    before.values().flatten().map(Vec::len).sum()
}

// Only the direct read/inspect path builds this candidate. No journal or locks
// are created by reading. A subsequent edit still validates every dependency
// under transaction locks, including bytes outside the displayed slices.
pub(crate) struct ReadVersion {
    root: PathBuf,
    identity: String,
    stamps: transaction::Stamps,
    before: Before,
}

impl ReadVersion {
    pub(crate) fn new(
        root: &Path,
        names: &[&str],
        opened: &[Res<(std::fs::File, u64)>],
    ) -> Option<Self> {
        if !(1..=24).contains(&names.len())
            || names.len() != opened.len()
            || !policy::in_scope(root)
        {
            return None;
        }
        let mut total = 0;
        let mut seen = HashSet::new();
        for (&name, item) in names.iter().zip(opened) {
            let (_, size) = item.as_ref().ok()?;
            policy::validate(name).ok()?;
            if *size > LIMIT as u64 || !seen.insert(name.to_lowercase()) {
                return None;
            }
            total += *size;
        }
        if total > BATCH as u64 {
            return None;
        }
        // Commit still performs full Git validation. Reads only pin the layout.
        let identity = policy::read_identity(root).ok()?;
        let mut stamps = transaction::Stamps::new();
        for (&name, item) in names.iter().zip(opened) {
            let path = policy::target(root, name).ok()?;
            let (file, _) = item.as_ref().ok()?;
            let stamp = transaction::read_stamp(file, &path).ok()?;
            stamps.insert(name.to_owned(), Some(stamp));
        }
        Some(Self {
            root: root.to_owned(),
            identity,
            stamps,
            before: Before::new(),
        })
    }

    pub(crate) fn record(&mut self, name: &str, raw: Vec<u8>) -> Option<transaction::Stamp> {
        self.before.insert(name.to_owned(), Some(raw));
        self.stamps.get(name).copied().flatten()
    }

    pub(crate) fn attach(self, body: &mut Value) {
        if body["exit_code"] != 0
            || body["truncated"] != false
            || body["skipped"] != 0
            || self.before.is_empty()
            || self.before.keys().ne(self.stamps.keys())
            || policy::confirm(&self.root, &self.identity).is_err()
        {
            return;
        }
        let snap = Arc::new(Snapshot {
            version: format!("{READ_PREFIX}{}", Uuid::new_v4().simple()),
            created: Instant::now(),
            identity: self.identity,
            before: self.before,
            stamps: self.stamps,
        });
        let Ok(mut store) = READ_POOL.lock() else {
            return;
        };
        let saved = store.save(self.root, &snap);
        drop(store);
        if saved.is_ok() {
            body["version"] = json!(snap.version);
            body["expires_in_s"] = json!(TTL.as_secs());
        }
    }
}

impl Sessions {
    // The caller keeps the evicted buffers until after releasing the registry lock.
    fn save(&mut self, root: PathBuf, snap: &Arc<Snapshot>) -> Res<Versions> {
        let mut retired = Versions::new();
        let mut items = if let Some(i) = self.0.iter().position(|e| e.0 == root) {
            let versions = &mut self.0[i].1;
            let mut excess = if snap.version.starts_with(READ_PREFIX) {
                let saved: usize = versions.iter().map(|v| byte_count(&v.before)).sum();
                (saved + byte_count(&snap.before)).saturating_sub(READ_BUDGET)
            } else {
                0
            };
            while versions.len() >= 12 || excess > 0 {
                let j = versions
                    .iter()
                    .position(|s| Arc::strong_count(s) == 1)
                    .ok_or("all snapshots busy")?;
                let old = versions.remove(j).unwrap();
                excess = excess.saturating_sub(byte_count(&old.before));
                retired.push_back(old);
            }
            self.0.remove(i).unwrap().1
        } else {
            if self.0.len() >= 4 {
                let i = self
                    .0
                    .iter()
                    .position(|e| e.1.iter().all(|s| Arc::strong_count(s) == 1))
                    .ok_or("all workspaces busy")?;
                retired = self.0.remove(i).unwrap().1;
            }
            Versions::new()
        };
        items.push_back(Arc::clone(snap));
        self.0.push_back((root, items));
        Ok(retired)
    }

    // An extra Arc is the reservation. Acquire only under the registry mutex.
    // Preview and validation errors release the reservation by dropping the Arc.
    fn reserve(&mut self, root: &Path, key: &str) -> Res<Arc<Snapshot>> {
        let i = self
            .0
            .iter()
            .position(|e| e.0 == root)
            .ok_or("no snapshot on this connection for cwd")?;
        let entry = self.0.remove(i).unwrap();
        let reserved = entry
            .1
            .iter()
            .find(|s| s.version == key && s.created.elapsed() <= TTL && Arc::strong_count(s) == 1)
            .cloned();
        self.0.push_back(entry);
        reserved.ok_or_else(|| "snapshot missing, in use or expired; read again".into())
    }

    fn consume(&mut self, root: &Path, snap: &Arc<Snapshot>) -> Res<()> {
        let versions = &mut self
            .0
            .iter_mut()
            .find(|e| e.0 == root)
            .ok_or("workspace reservation lost")?
            .1;
        let index = versions
            .iter()
            .position(|v| Arc::ptr_eq(v, snap))
            .ok_or("snapshot reservation lost")?;
        versions.remove(index);
        Ok(())
    }
}

fn string<'a>(v: &'a Value, k: &str) -> Res<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("expected string {k}"))
}
fn fields(v: &Value, names: &[&str]) -> Res<()> {
    if v.as_object()
        .is_some_and(|m| m.keys().all(|k| names.contains(&k.as_str())))
    {
        Ok(())
    } else {
        Err("invalid object fields".into())
    }
}

pub(crate) fn mixed_eol(bytes: &[u8]) -> bool {
    bytes.contains(&b'\r')
        && bytes.iter().enumerate().any(|(i, c)| match *c {
            b'\r' => bytes.get(i + 1) != Some(&b'\n'),
            b'\n' => i == 0 || bytes[i - 1] != b'\r',
            _ => false,
        })
}

pub(crate) fn decode(data: Option<&[u8]>) -> Res<Cow<'_, str>> {
    let bytes = data.unwrap_or_default();
    if bytes.contains(&0) || bytes.len() > LIMIT {
        return Err("binary file or size limit".into());
    }
    let text = std::str::from_utf8(bytes.strip_prefix(BOM).unwrap_or(bytes))
        .map_err(|_| "invalid UTF-8")?;
    Ok(if text.as_bytes().contains(&b'\r') {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    })
}

fn snapshot(root: &Path, files: &Value) -> Res<Value> {
    let files = files
        .as_array()
        .filter(|v| (1..=24).contains(&v.len()))
        .ok_or("expected 1..24 distinct source files")?;
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut ranges = Vec::new();
    for f in files {
        fields(f, &["path", "start", "end"])?;
        let name = string(f, "path")?;
        policy::validate(name)?;
        if seen.insert(name.to_lowercase()) {
            names.push(name.to_owned());
        } else if !names.iter().any(|n| n == name) {
            return Err("ambiguous source path case".into());
        }
        let start = f
            .get("start")
            .map_or(Some(1), Value::as_u64)
            .filter(|n| *n > 0)
            .ok_or("invalid start")?;
        let end = if f["end"].is_null() {
            u64::MAX
        } else {
            f["end"].as_u64().ok_or("invalid end")?
        };
        if end < start {
            return Err("invalid range".into());
        }
        ranges.push((name, start, end));
    }
    let (identity, before, stamps) = transaction::snapshot(root, &names)?;
    policy::confirm(root, &identity)?;
    let mut rows = Vec::with_capacity(names.len());
    let mut budget = 48000;
    for (name, start, end) in ranges {
        let data = before[name].as_deref();
        let body = decode(data)?;
        let chunk = if start == 1 && end == u64::MAX {
            body.as_ref()
        } else {
            let mut lines = body.split_inclusive('\n');
            let offset = lines
                .by_ref()
                .take((start - 1) as usize)
                .map(str::len)
                .sum::<usize>();
            let count = lines
                .take((end - start + 1) as usize)
                .map(str::len)
                .sum::<usize>();
            &body[offset..offset + count]
        };
        let used = chunk.chars().count();
        if used > budget {
            return Err("select smaller start/end slices; snapshot limit 48000 chars".into());
        }
        budget -= used;
        let code = match data {
            None => "NEW_FILE",
            Some(_) if stamps[name].is_some_and(|s| s.readonly) => "READ_ONLY",
            Some(bytes) if mixed_eol(bytes) => "MIXED_EOL",
            Some(_) => "READY",
        };
        rows.push(
            json!({"path":name,"exists":data.is_some(),"start":start,"text":chunk,
            "editability":crate::capability::hint(code)}),
        );
    }
    let version = Uuid::new_v4().simple().to_string();
    let snap = Arc::new(Snapshot {
        version: version.clone(),
        created: Instant::now(),
        identity,
        before,
        stamps,
    });
    let key = root.to_owned();
    let retired = POOL
        .lock()
        .map_err(|_| "snapshot registry unavailable")?
        .save(key, &snap)?;
    drop(snap);
    drop(retired);
    Ok(json!({"ok":true,"version":version,"files":rows,"expires_in_s":TTL.as_secs()}))
}

fn is_python(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".py") || n.ends_with(".pyi")
}

// Compile every intermediate Python version in one isolated interpreter.
// Only the fixed helper is executed. No source text appears on the command line.
fn syntax(sources: Vec<String>) -> Res<()> {
    if sources.is_empty() {
        return Ok(());
    }
    let python = std::env::var_os("PWSH_POOL_PYTHON")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .ok_or("Set PWSH_POOL_PYTHON to an absolute python.exe path for Python edits")?;
    const CHECK:&str="import sys,json\nfor source in json.load(sys.stdin.buffer):\n compile(source,'<edit>','exec',dont_inherit=True)";
    let mut child = Command::new(&python)
        .args(["-I", "-S", "-B", "-c", CHECK])
        .current_dir(python.parent().ok_or("Invalid Python directory")?)
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Python syntax checker unavailable")?;
    let stdin = child.stdin.take().ok_or("Python input unavailable")?;
    let writer = std::thread::spawn(move || serde_json::to_writer(stdin, &sources));
    let start = Instant::now();
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if start.elapsed() < Duration::from_secs(8) => {
                std::thread::sleep(Duration::from_millis(3))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Python syntax check interrupted".into());
            }
        }
    };
    if !writer.join().is_ok_and(|r| r.is_ok()) || !success {
        return Err("invalid Python or syntax check failed".into());
    }
    Ok(())
}

fn prepare(
    name: &str,
    data: Option<&[u8]>,
    old: &str,
    new: &str,
    python: &mut Vec<String>,
) -> Res<Vec<u8>> {
    if [old, new]
        .iter()
        .any(|s| s.len() > LIMIT || s.contains(['\r', '\0']))
    {
        return Err("use bounded UTF-8 strings with LF".into());
    }
    let before = decode(data)?;
    let crlf = data.is_some_and(|b| b.strip_prefix(BOM).unwrap_or(b).len() > before.len());
    let after = if let Some(bytes) = data {
        let unique = || format!("expected one exact old fragment: {name}");
        let first = old.chars().next().ok_or_else(unique)?;
        let offset = before.find(old).ok_or_else(unique)?;
        // Search from the next scalar, so overlapping occurrences still conflict.
        if before[offset + first.len_utf8()..].contains(old) {
            return Err(unique());
        }
        if mixed_eol(bytes) {
            return Err("mixed or unsupported line endings".into());
        }
        let mut out = String::with_capacity(before.len() - old.len() + new.len());
        out.push_str(&before[..offset]);
        out.push_str(new);
        out.push_str(&before[offset + old.len()..]);
        out
    } else {
        if !old.is_empty() || new.is_empty() {
            return Err(format!("missing target: {name}"));
        }
        new.to_owned()
    };
    if after == before.as_ref() || after.len() > LIMIT {
        return Err(format!("unchanged or oversized: {name}"));
    }
    let mut bytes = Vec::with_capacity(after.len() + BOM.len());
    if data.is_some_and(|d| d.starts_with(BOM)) || name.to_ascii_lowercase().ends_with(".ps1") {
        bytes.extend_from_slice(BOM)
    }
    if crlf {
        for line in after.split_inclusive('\n') {
            if let Some(body) = line.strip_suffix('\n') {
                bytes.extend_from_slice(body.as_bytes());
                bytes.extend_from_slice(b"\r\n");
            } else {
                bytes.extend_from_slice(line.as_bytes());
            }
        }
    } else {
        bytes.extend_from_slice(after.as_bytes())
    }
    if bytes.len() > LIMIT {
        return Err("encoded size limit".into());
    }
    if is_python(name) {
        python.push(after)
    }
    Ok(bytes)
}

fn summary(name: &str, old: Option<&[u8]>, body: &[u8]) -> Res<Value> {
    let before = decode(old)?;
    let after = decode(Some(body))?;
    let prefix = before
        .bytes()
        .zip(after.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let mut boundary = prefix;
    while !after.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let same = &after[..boundary];
    let line = same.bytes().filter(|c| *c == b'\n').count() + 1;
    let first = same
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .chars()
        .count()
        .saturating_sub(50);
    let line_start = same.rfind('\n').map_or(0, |i| i + 1);
    let excerpt: String = after[line_start..]
        .split('\n')
        .next()
        .unwrap_or("")
        .chars()
        .skip(first)
        .take(160)
        .collect();
    Ok(
        json!({"path":name,"bytes":body.len(),"sha256":format!("{:x}",Sha256::digest(body)),
        "created":old.is_none(),"line":line,"excerpt":excerpt,
        "python_syntax":if is_python(name){"passed"}else{"not_checked"}}),
    )
}

fn preview(before: &Before, after: &After, names: &[String]) -> Res<Value> {
    let mut diff = String::new();
    let mut budget = 32000;
    for name in names {
        let a = decode(before[name].as_deref())?;
        let b = decode(Some(&after[name]))?;
        if a.chars().count() + b.chars().count() > 120000 {
            return Ok(
                json!({"ok":true,"preview":true,"diff":diff,"truncated":true,"large_file":name}),
            );
        }
        let delta = TextDiff::configure()
            .timeout(Duration::from_millis(150))
            .diff_lines(&*a, &*b);
        let mut text = delta
            .unified_diff()
            .context_radius(2)
            .header(&format!("a/{name}"), &format!("b/{name}"))
            .to_string();
        if a.ends_with('\n') != b.ends_with('\n') {
            text.push_str(if b.ends_with('\n') {
                "Final newline: True\n"
            } else {
                "Final newline: False\n"
            });
        }
        for line in text.split_inclusive('\n') {
            let used = line.chars().count();
            if used > budget {
                return Ok(json!({"ok":true,"preview":true,"diff":diff,"truncated":true}));
            }
            budget -= used;
            diff.push_str(line);
        }
    }
    Ok(json!({"ok":true,"preview":true,"diff":diff.trim_end_matches('\n'),"truncated":false}))
}

fn edit(root: &Path, args: &Value) -> Res<Value> {
    let version = string(args, "version")?;
    let changes = args["edits"]
        .as_array()
        .filter(|v| (1..=48).contains(&v.len()))
        .ok_or("expected 1..48 changes")?;
    let dry = args
        .get("preview")
        .map_or(Some(false), Value::as_bool)
        .ok_or("invalid preview")?;
    let pool = registry(version);
    let snap = pool
        .lock()
        .map_err(|_| "snapshot registry unavailable")?
        .reserve(root, version)?;
    let mut after = After::new();
    let mut names = Vec::new();
    let mut python = Vec::new();
    for c in changes {
        fields(c, &["path", "old", "new"])?;
        let name = string(c, "path")?;
        policy::validate(name)?;
        let old = snap.before.get(name).ok_or("target outside snapshot")?;
        let input = after.get(name).map(Vec::as_slice).or(old.as_deref());
        let bytes = prepare(
            name,
            input,
            string(c, "old")?,
            string(c, "new")?,
            &mut python,
        )?;
        if after.insert(name.to_owned(), bytes).is_none() {
            names.push(name.to_owned())
        }
    }
    if after.values().map(Vec::len).sum::<usize>() > BATCH
        || after
            .iter()
            .any(|(n, b)| snap.before[n].as_ref() == Some(b))
    {
        return Err("batch output limit or no effective change".into());
    }
    syntax(python)?;
    if dry {
        snap.commit(root, &after, true)?;
        return preview(&snap.before, &after, &names);
    }
    let files = names
        .iter()
        .map(|n| summary(n, snap.before[n].as_deref(), &after[n]))
        .collect::<Res<Vec<_>>>()?;
    // A real commit is single-use even if the writer fails or unwinds. This
    // also frees a registry slot while durable I/O is still in flight.
    pool.lock()
        .map_err(|_| "snapshot registry unavailable")?
        .consume(root, &snap)?;
    let outcome = snap.commit(root, &after, false)?;
    Ok(commit_reply(outcome, files, names))
}

fn commit_reply(
    outcome: transaction::CommitOutcome,
    files: Vec<Value>,
    names: Vec<String>,
) -> Value {
    let mut reply = json!({
        "ok": true, "verified": true, "files": files,
        "written": names, "receipt": outcome.receipt
    });
    if let Some(problem) = outcome.cleanup_error {
        reply["committed"] = json!(true);
        reply["cleanup_failed"] = json!(true);
        reply["warning"] = json!(format!(
            "Changes committed and verified. Do not retry the edit. Inspect the journal using the receipt. Cleanup failed: {problem}"
        ));
    }
    reply
}

pub fn dispatch(tool: &str, args: &Value) -> Res<Value> {
    let outcome = (|| {
        let root = Path::new(string(args, "cwd")?);
        match tool {
            "edit_snapshot" => {
                fields(args, &["cwd", "files"])?;
                snapshot(root, &args["files"])
            }
            "batch_edit" => {
                fields(args, &["cwd", "version", "edits", "preview"])?;
                edit(root, args)
            }
            _ => Err("unknown edit tool".into()),
        }
    })();
    Ok(match outcome {
        Ok(mut r) => {
            r["exit_code"] = json!(0);
            r["stderr"] = json!("");
            if r.get("truncated").is_none() {
                r["truncated"] = json!(false)
            }
            r
        }
        Err(e) => json!({"ok":false,"exit_code":1,"stderr":e,"truncated":false}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_edit() {
        let mut py = Vec::new();
        let s = b"\xef\xbb\xbfx = 1\r\n";
        let b = prepare("a.py", Some(s), "1", "2", &mut py).unwrap();
        assert_eq!(b, b"\xef\xbb\xbfx = 2\r\n");
        assert_eq!(py, ["x = 2\n"]);
        assert_eq!(summary("a.py", Some(s), &b).unwrap()["excerpt"], "x = 2");
        assert!(prepare("a.ts", Some(b"aaa"), "aa", "z", &mut py).is_err());
        assert!(prepare("a.ts", Some(b"a\nb\r\n"), "b", "z", &mut py).is_err());
        assert!(prepare("a.ts", None, "old", "new", &mut py).is_err());
        assert!(prepare("a.ps1", None, "", "echo 1", &mut py)
            .unwrap()
            .starts_with(BOM));
    }

    #[test]
    fn committed_cleanup_failure_is_not_a_retryable_edit() {
        let simulate = |cleanup_error: Option<String>| {
            commit_reply(
                transaction::CommitOutcome {
                    receipt: "ticket".into(),
                    cleanup_error,
                },
                vec![json!({"path": "a.rs"})],
                vec!["a.rs".into()],
            )
        };
        let normal = simulate(None);
        assert_eq!(
            normal,
            json!({
                "ok": true, "verified": true, "files": [{"path": "a.rs"}],
                "written": ["a.rs"], "receipt": "ticket"
            })
        );
        let warning = simulate(Some("marker busy".into()));
        for key in ["ok", "verified", "files", "written", "receipt"] {
            assert_eq!(warning[key], normal[key]);
        }
        assert_eq!(warning["committed"], true);
        assert_eq!(warning["cleanup_failed"], true);
        let message = warning["warning"].as_str().unwrap();
        assert!(message.contains("Do not retry"));
        assert!(message.contains("marker busy"));
    }

    #[test]
    fn unicode_overlap_and_excerpt() {
        let mut py = Vec::new();
        assert!(prepare("t.rs", Some("甲甲甲".as_bytes()), "甲甲", "乙", &mut py).is_err());
        let old = "first\r\n中一\r\nend".as_bytes();
        let out = prepare("t.rs", Some(old), "一", "丁", &mut py).unwrap();
        assert_eq!(out, "first\r\n中丁\r\nend".as_bytes());
        let row = summary("t.rs", Some(old), &out).unwrap();
        assert_eq!(row["line"], 2);
        assert_eq!(row["excerpt"], "中丁");
        assert!(matches!(decode(Some(b"line\n")), Ok(Cow::Borrowed(_))));
    }

    fn token(i: usize) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            version: i.to_string(),
            created: Instant::now(),
            identity: "head".into(),
            before: Before::new(),
            stamps: transaction::Stamps::default(),
        })
    }

    #[test]
    fn read_versions_use_a_separate_bounded_cache() {
        assert!(!std::ptr::eq(registry("r:token"), registry("token")));
        let root = Path::new("E:/Workspaces/sample");
        let mut store = Sessions::default();
        for i in 0..3 {
            let mut snap = token(i);
            let entry = Arc::get_mut(&mut snap).unwrap();
            entry.version = format!("r:{i}");
            entry.before.insert("a.rs".into(), Some(vec![0; BATCH]));
            store.save(root.to_owned(), &snap).unwrap();
        }
        assert!(store.reserve(root, "r:0").is_err());
        let hold = store.reserve(root, "r:1").unwrap();
        assert!(store.reserve(root, "r:1").is_err());
        store.consume(root, &hold).unwrap();
        assert!(store.reserve(root, "r:1").is_err());
        assert!(store.reserve(root, "r:2").is_ok());
    }

    #[test]
    fn equal_contents_keep_independent_snapshot_stamps() {
        let root = Path::new("E:/Workspaces/sample");
        let mut store = Sessions::default();
        for i in 0..2 {
            let mut snap = token(i);
            let inner = Arc::get_mut(&mut snap).unwrap();
            inner.before.insert("a.rs".into(), Some(b"A".to_vec()));
            inner
                .stamps
                .insert("a.rs".into(), Some(transaction::Stamp::default()));
            store.save(root.to_owned(), &snap).unwrap();
        }
        let stale = store.reserve(root, "0").unwrap();
        let fresh = store.reserve(root, "1").unwrap();
        assert_eq!(stale.before, fresh.before);
        assert!(!std::ptr::eq(
            stale.stamps["a.rs"].as_ref().unwrap(),
            fresh.stamps["a.rs"].as_ref().unwrap()
        ));
        store.consume(root, &stale).unwrap();
        drop(fresh);
        assert!(store.reserve(root, "0").is_err());
        assert!(store.reserve(root, "1").is_ok());
    }

    #[test]
    fn busy_tokens_survive_eviction() {
        let root = Path::new("E:/Workspaces/sample");
        let mut store = Sessions::default();
        for i in 0..12 {
            store.save(root.to_owned(), &token(i)).unwrap();
        }
        let busy: Vec<_> = (0..12)
            .map(|i| store.reserve(root, &i.to_string()).unwrap())
            .collect();
        assert!(store.save(root.to_owned(), &token(12)).is_err());
        let mut busy = busy;
        drop(busy.remove(5));
        let retired = store.save(root.to_owned(), &token(12)).unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].version, "5");
        for snap in busy {
            store.consume(root, &snap).unwrap();
        }
        assert!(store.reserve(root, "12").is_ok());
    }

    #[test]
    fn ten_writers_one_reservation() {
        let root = Path::new("E:/Workspaces/sample");
        let store = Mutex::new(Sessions::default());
        store
            .lock()
            .unwrap()
            .save(root.to_owned(), &token(0))
            .unwrap();
        let barrier = std::sync::Barrier::new(10);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..10)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let result = store.lock().unwrap().reserve(root, "0");
                        barrier.wait();
                        if let Ok(snap) = result {
                            store.lock().unwrap().consume(root, &snap).unwrap();
                            return 1;
                        }
                        0
                    })
                })
                .collect();
            assert_eq!(
                handles.into_iter().map(|h| h.join().unwrap()).sum::<i32>(),
                1
            );
        });
        assert!(store.lock().unwrap().reserve(root, "0").is_err());
    }

    #[test]
    fn reserve_release_and_consume() {
        let mut store = Sessions::default();
        let p = Path::new("E:/Workspaces/sample");
        let snap = Snapshot {
            version: "v".into(),
            created: Instant::now(),
            identity: "head".into(),
            before: Before::new(),
            stamps: transaction::Stamps::default(),
        };
        store.save(p.to_owned(), &Arc::new(snap)).unwrap();
        let reservation = store.reserve(p, "v").unwrap();
        assert!(store.reserve(p, "v").is_err());
        assert!(store
            .reserve(Path::new("E:/Workspaces/other"), "v")
            .is_err());
        drop(reservation);
        let snap = store.reserve(p, "v").unwrap();
        store.consume(p, &snap).unwrap();
        assert!(store.consume(p, &snap).is_err());
        drop(snap);
        assert!(store.reserve(p, "v").is_err());
    }
}
