//! Connection-local read history and test reservations. Never replay output or exit codes.
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

const WINDOW: Duration = Duration::from_secs(120);
const READ_LIMIT: usize = 256;
const READER_LIMIT: usize = 16;

pub(crate) fn flagged(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn reason(a: &Value) -> bool {
    a["focus_reason"]
        .as_str()
        .is_some_and(|s| s.trim().chars().count() >= 3)
}

fn absolute(cwd: &Path) -> bool {
    cwd.is_absolute()
        && !cwd.to_string_lossy().replace('/', "\\").starts_with("\\\\")
        && !cwd.components().any(|c| c == Component::ParentDir)
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct Slice {
    path: PathBuf,
    start: u64,
    end: Option<u64>,
}

fn identity(a: &Value, f: &Value) -> Option<Slice> {
    let cwd = Path::new(a["cwd"].as_str()?);
    let rel = f["path"].as_str()?;
    if !absolute(cwd)
        || rel.is_empty()
        || rel.contains(':')
        || !Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    Some(Slice {
        path: cwd.join(rel),
        start: f["start"].as_u64().unwrap_or(1),
        end: f["end"].as_u64(),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp(SystemTime, Option<SystemTime>, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = path.metadata().ok()?;
    Some(Stamp(
        meta.modified().ok()?,
        meta.created().ok(),
        meta.len(),
    ))
}

struct Record {
    at: Instant,
    stamp: Stamp,
    last_line: Option<u64>,
}

#[derive(Default)]
struct Reads {
    readers: HashMap<Option<Key>, Reader>,
}

#[derive(Default)]
struct Reader {
    seen: HashMap<Slice, Record>,
    last_search: Option<(Instant, Key)>,
    scope: String,
    last: Option<Instant>,
    count: usize,
}

static READS: LazyLock<Mutex<Reads>> = LazyLock::new(Default::default);

// The identity only scopes read hints. Keep no raw agent names or per-agent test leases.
fn reader_id(a: &Value) -> Option<Key> {
    a["agent_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Sha256::digest(s.as_bytes()).into())
}

impl Reads {
    fn before(&self, a: &Value) -> Result<(), String> {
        let id = reader_id(a);
        // Anonymous calls may be from different agents sharing a transport.
        if id.is_none() {
            return Ok(());
        }
        self.readers.get(&id).map_or(Ok(()), |r| r.before(a))
    }

    fn record(&mut self, name: &str, a: &Value, body: &Value) -> Presentation {
        let snapshot = name == "edit_snapshot";
        if body["exit_code"] != 0
            || flagged(&body["stderr"])
            || flagged(&body["skipped"])
            || (snapshot && body["ok"] != true)
        {
            return Presentation::default();
        }
        let id = reader_id(a);
        self.readers.retain(|_, r| r.active());
        if self.readers.len() >= READER_LIMIT && !self.readers.contains_key(&id) {
            if let Some((&oldest, _)) = self.readers.iter().min_by_key(|(_, r)| r.last) {
                self.readers.remove(&oldest);
            }
        }
        self.readers
            .entry(id)
            .or_default()
            .record(snapshot, a, body)
    }

    fn invalidate(&mut self) {
        for reader in self.readers.values_mut() {
            reader.seen.clear();
            reader.last_search = None;
        }
    }
}

impl Reader {
    fn active(&self) -> bool {
        self.last.is_some_and(|t| t.elapsed() < WINDOW)
    }

    fn repeated(&self, mut key: Slice) -> bool {
        let record = self.seen.get(&key).or_else(|| {
            let end = key.end.take()?;
            self.seen.get(&key).filter(|r| r.last_line == Some(end))
        });
        record
            .is_some_and(|r| r.at.elapsed() < WINDOW && stamp(&key.path).as_ref() == Some(&r.stamp))
    }

    fn before(&self, a: &Value) -> Result<(), String> {
        if reason(a)
            || ["patterns", "paths", "dirs", "inspect"]
                .iter()
                .any(|k| flagged(&a[*k]))
        {
            return Ok(());
        }
        if let Some(files) = a["files"].as_array() {
            if !files.is_empty()
                && files
                    .iter()
                    .all(|f| identity(a, f).is_some_and(|k| self.repeated(k)))
            {
                return Err("This connection already returned these unchanged slices. Reuse the output or supply focus_reason for missing context or independent review.".into());
            }
        }
        Ok(())
    }

    fn record(&mut self, snapshot: bool, a: &Value, body: &Value) -> Presentation {
        let mut plan = Presentation::default();
        let now = Instant::now();
        let cwd = a["cwd"].as_str().unwrap_or_default();
        if self.scope != cwd {
            self.scope = cwd.to_owned();
            self.last_search = None;
            self.seen.clear();
            self.count = 0;
        }
        self.last = Some(now);
        self.count += 1;
        let focus = !snapshot
            && (!reason(a)
                || a["focus_reason"].as_str().is_some_and(|r| {
                    r.contains('|')
                        && !r.trim_start().starts_with("必要复核:")
                        && !r.trim_start().starts_with("final:")
                }));
        if focus && reader_id(a).is_none() && self.before(a).is_err() {
            plan.hint = Some(
                "Unchanged ranges already returned. Reuse them and request only missing lines.",
            );
        }
        // Search results can change independently of file metadata. Always run the query,
        // then compare one digest per reader. Never retain terms or matched source.
        if !snapshot && flagged(&a["patterns"]) {
            let previous = self.last_search.take();
            if focus
                && !flagged(&body["truncated"])
                && !flagged(&a["files"])
                && !flagged(&a["dirs"])
                && !flagged(&a["paths"])
                && body["matches"].is_array()
            {
                let hits = &body["matches"];
                let key = Sha256::digest(format!("{a}\n{hits}")).into();
                if previous.is_some_and(|(at, old)| at.elapsed() < WINDOW && old == key) {
                    plan.hint = Some(if flagged(hits) {
                        "Same search and hits. Reuse them or read only the missing lines around a hit."
                    } else {
                        "Same empty search. Check scope or change the term before searching again."
                    });
                }
                self.last_search = Some((now, key));
            }
        }
        if focus && matches!(self.count, 3 | 6 | 10) {
            plan.checkpoint = Some(self.count);
        }
        let (Some(requests), Some(files)) = (a["files"].as_array(), body["files"].as_array())
        else {
            return plan;
        };
        if requests.len() != files.len() {
            return plan;
        }
        let mut remaining = 18000;
        for (index, (req, f)) in requests.iter().zip(files).enumerate() {
            let (Some(key), Some(text)) = (identity(a, req), f["text"].as_str()) else {
                continue;
            };
            if text.is_empty() || flagged(&f["error"]) || f["exists"] == false {
                continue;
            }
            let file_name = key
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let directive = matches!(
                file_name.as_str(),
                "agents.md" | "claude.md" | "agents.override.md" | "skill.md"
            );
            // A single selection already has the native text cap. Budget broad
            // multi-file reads separately so a long first file leaves room for siblings.
            let shown = if focus && files.len() > 1 && key.end.is_none() && !directive {
                let shown = preview(text, remaining.min(12000));
                remaining -= shown.chars().count();
                shown
            } else {
                text
            };
            if shown.len() != text.len() {
                plan.cuts.push((index, shown.len()));
                // A partial preview is not evidence that the full range was read.
                continue;
            }
            if flagged(&body["truncated"]) || flagged(&f["truncated"]) {
                continue;
            }
            let Some(stamp) = stamp(&key.path) else {
                continue;
            };
            if self.seen.len() >= READ_LIMIT {
                self.seen.clear();
            }
            let last_line = Some(key.start.saturating_add(text.lines().count() as u64 - 1));
            self.seen.insert(
                key,
                Record {
                    at: now,
                    stamp,
                    last_line,
                },
            );
        }
        plan
    }
}

fn preview(text: &str, budget: usize) -> &str {
    let Some((index, _)) = text.char_indices().nth(budget) else {
        return text;
    };
    let prefix = &text[..index];
    prefix.rfind('\n').map_or(prefix, |i| &prefix[..=i])
}

fn continuation(a: &Value, body: &mut Value) {
    let Some(requests) = a["files"].as_array() else {
        return;
    };
    let Some(rows) = body.get_mut("files").and_then(Value::as_array_mut) else {
        return;
    };
    let returned = rows.len();
    for (row, request) in rows.iter_mut().zip(requests) {
        if row["truncated"] != true {
            continue;
        }
        let Some(text) = row["text"].as_str() else {
            continue;
        };
        let start = request["start"].as_u64().unwrap_or(1);
        if let Some(last) = text.rfind('\n') {
            let lines = text.matches('\n').count() as u64;
            // The native hard cap can land inside a line. Resume at that line.
            if last + 1 < text.len() {
                row["text"] = json!(&text[..=last]);
            }
            row["next_start"] = json!(start.saturating_add(lines));
        } else if requests.len() > 1 {
            row["next_start"] = json!(start);
        } else {
            row["read_hint"] = json!("One line exceeds the text cap. Search for a specific term.");
        }
    }
    if returned < requests.len() {
        body["next_file_index"] = json!(returned);
    }
}

// The runtime records the original native result and then presents the corresponding
// response on the same thread. Only byte offsets and counters survive between hooks.
#[derive(Default)]
struct Presentation {
    hint: Option<&'static str>,
    checkpoint: Option<usize>,
    cuts: Vec<(usize, usize)>,
}

thread_local! {
    static DISPLAY: Cell<Presentation> = Cell::default();
    static PENDING: Cell<Option<Ticket>> = const { Cell::new(None) };
}

pub fn display(name: &str, a: &Value, body: &mut Value) {
    if !matches!(name, "read_files" | "inspect_files" | "search_files") {
        return;
    }
    let plan = DISPLAY.with(Cell::take);
    if let Some(hint) = plan.hint {
        body["read_hint"] = json!(hint);
    } else if let Some(n) = plan.checkpoint {
        body["read_checkpoint"] = json!(format!(
            "Read {n}. Act if ready. For a gap, use a line range or search with context=2."
        ));
    }
    for (i, bytes) in plan.cuts {
        let f = &mut body["files"][i];
        if let Some(prefix) = f["text"].as_str().and_then(|s| s.get(..bytes)) {
            f["text"] = json!(prefix);
            f["truncated"] = json!(true);
            body["truncated"] = json!(true);
        }
    }
    if body["truncated"] == true {
        continuation(a, body);
        if body["next_file_index"].is_number()
            || body["files"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["truncated"] == true))
        {
            body["focus"] = json!("Read only missing files individually. Set start to next_start. next_file_index is zero-based.");
        }
    }
}

static CHECK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A(?:",
        r"(?:npm|pnpm|yarn|bun)(?:\.cmd)?\s+(?:run\s+)?(?:test|check|test:unit|test:e2e)",
        r"|(?:python(?:\.exe)?\s+-m\s+)?pytest|python(?:\.exe)?\s+-m\s+unittest",
        r"|cargo\s+test|go\s+test|(?:npx\s+(?:--no-install\s+)?)?vitest\s+run|node\s+--test",
        r"|(?:npx\s+)?playwright\s+test|dotnet\s+test",
        r"|(?:(?:pwsh|powershell)(?:\.exe)?\s+(?:-(?:NoProfile|NonInteractive|ExecutionPolicy\s+\w+)\s+)*-File\s+)?",
        r#"["']?(?:\.[\\/])?tools[\\/](?:run_tests|check_project)\.ps1["']?"#,
        r#"|(?:& )?["']?[\w.:\\ /-]*godot[\w.-]*["']?\s+--headless\s+[\w.:\\ /-]*gut_cmdln\.gd"#,
        r#")(?:[ \t]+[\w.:=,\\ /@+"'-]+)?\z"#,
    )).unwrap()
});
// Only a full run is shareable. -Tests and -ListOnly are scoped work.
static FULL_FAST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A(?:&\s+|(?:pwsh|powershell)(?:\.exe)?\s+",
        r"(?:-(?:NoProfile|NonInteractive|ExecutionPolicy\s+\w+)\s+)*-File\s+)?",
        r#"["']?(?:\.[\\/])?tools[\\/]run_tests_fast\.ps1["']?"#,
        r"(?:[ \t]+-(?:Max(?:\s+|:)\d+|NoFixedFps|NoCaveShards))*\z",
    ))
    .unwrap()
});
static FAILURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*(?:ERROR\b|FAIL(?:ED)?\b|Traceback\b|panic:)").unwrap());

type Key = [u8; 32];

fn project(cwd: &Path) -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("PWSH_POOL_PROJECT_ROOT").map(PathBuf::from) {
        if absolute(&root) && cwd.starts_with(&root) {
            return Some(root);
        }
    }
    if let Some(root) = cwd.ancestors().take(6).find(|d| d.join(".git").exists()) {
        return Some(root.to_owned());
    }
    [
        "package.json",
        "pyproject.toml",
        "Cargo.toml",
        "go.mod",
        "project.godot",
    ]
    .iter()
    .any(|f| cwd.join(f).is_file())
    .then(|| cwd.to_owned())
}

fn skip(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "__pycache__"
                | "node_modules"
                | "graphify-out"
                | "dist"
                | "target"
                | "coverage"
                | "build"
                | "test-results"
                | "checks.db"
                | "checks.db-journal"
                | "checks.db-wal"
                | "checks.db-shm"
                | "auth.json"
                | "settings_config"
        )
}

// A changed, inaccessible or unbounded tree cannot support a success reservation.
fn fingerprint(cwd: &Path) -> Option<Key> {
    let deadline = Instant::now() + Duration::from_millis(280);
    let mut stack = vec![project(cwd)?];
    let mut count = 0;
    let mut hash = Sha256::new();
    while let Some(dir) = stack.pop() {
        let mut entries = Vec::new();
        for entry in fs::read_dir(dir).ok()? {
            count += 1;
            if count > 28000 || Instant::now() >= deadline {
                return None;
            }
            let entry = entry.ok()?;
            if !skip(entry.file_name().to_str()?) {
                entries.push(entry.path());
            }
        }
        entries.sort_unstable();
        for path in entries {
            if Instant::now() >= deadline {
                return None;
            }
            let meta = path.symlink_metadata().ok()?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    continue; // reparse point, including junctions
                }
            }
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else {
                hash.update(path.to_str()?.as_bytes());
                hash.update(format!(
                    ":{:?}:{:?}:{}\0",
                    meta.modified().ok()?,
                    meta.created().ok(),
                    meta.len()
                ));
            }
        }
    }
    Some(hash.finalize().into())
}

#[derive(Clone)]
struct Ticket {
    key: Key,
    owner: u64,
    cwd: PathBuf,
    signature: Option<Key>,
}

struct Lease {
    owner: u64,
    done: bool,
    expires: Instant,
}

#[derive(Default)]
struct Tests {
    leases: HashMap<Key, Lease>,
    jobs: HashMap<String, Ticket>,
    next: u64,
}

static TESTS: LazyLock<Mutex<Tests>> = LazyLock::new(Default::default);

impl Tests {
    fn reserve(&mut self, mut ticket: Ticket, ttl: u64, force: bool) -> Result<Ticket, String> {
        let now = Instant::now();
        self.leases.retain(|_, l| l.expires > now);
        self.jobs
            .retain(|_, t| self.leases.get(&t.key).is_some_and(|l| l.owner == t.owner));
        if let Some(lease) = self.leases.get(&ticket.key).filter(|_| !force) {
            let note = if lease.done {
                "A matching check exited with code 0. Review its output and test only uncovered changes."
            } else {
                "A matching check is running. Do independent work first, then collect the original job or ask its owner for results."
            };
            return Err(format!("{note} This call did not execute. Use focus_reason for changed inputs, independent review or a fresh final run."));
        }
        self.next += 1;
        ticket.owner = self.next;
        self.leases.insert(
            ticket.key,
            Lease {
                owner: ticket.owner,
                done: false,
                expires: now + Duration::from_secs(ttl),
            },
        );
        Ok(ticket)
    }

    fn finish(&mut self, ticket: Ticket, job: Option<&str>, running: bool, passed: bool) {
        let Some(lease) = self.leases.get_mut(&ticket.key) else {
            return;
        };
        if lease.owner != ticket.owner || lease.done || lease.expires <= Instant::now() {
            return;
        }
        if let Some(id) = job {
            if running {
                self.jobs.insert(id.to_owned(), ticket);
                return;
            }
            self.jobs.remove(id);
        }
        if passed {
            lease.done = true;
            lease.expires = Instant::now() + Duration::from_secs(180);
        } else {
            self.leases.remove(&ticket.key);
        }
    }
}

pub(crate) fn whole_runner(command: &str) -> bool {
    FULL_FAST.is_match(command)
        || (CHECK.is_match(command)
            && (command.ends_with("run_tests.ps1") || command.ends_with("check_project.ps1")))
}

pub(crate) fn is_check(command: &str) -> bool {
    CHECK.is_match(command) || FULL_FAST.is_match(command)
}

fn reserve(name: &str, a: &Value) -> Result<Option<Ticket>, String> {
    if name == "job" {
        if a["action"] == "log" {
            return Ok(None);
        }
        let tests = TESTS.lock().unwrap_or_else(|e| e.into_inner());
        return Ok(a["job_id"]
            .as_str()
            .and_then(|id| tests.jobs.get(id))
            .cloned());
    }
    let command = a["command"].as_str().unwrap_or_default().trim();
    let cwd = Path::new(a["cwd"].as_str().unwrap_or_default());
    if !absolute(cwd) || !is_check(command) {
        return Ok(None);
    }
    let signature = fingerprint(cwd);
    let shell = a["shell"].as_str().unwrap_or("auto");
    let payload = json!([
        cwd.to_string_lossy().replace('/', "\\").to_lowercase(),
        shell,
        command,
        signature
    ]);
    let key = Sha256::digest(payload.to_string()).into();
    let ticket = Ticket {
        key,
        owner: 0,
        cwd: cwd.to_owned(),
        signature,
    };
    let limit = if name == "start_long" {
        &a["timeout_s"]
    } else {
        &a["background_timeout_s"]
    };
    let ttl = 15 + limit.as_u64().unwrap_or(600).clamp(10, 3600);
    TESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reserve(ticket, ttl, reason(a))
        .map(Some)
}

pub(crate) fn successful(body: &Value) -> bool {
    body["exit_code"] == 0
        && body["ok"] != false
        && body["executed"] != false
        && ![
            "running",
            "error",
            "cancelled",
            "timed_out",
            "truncated",
            "upstream_truncated",
            "skipped",
        ]
        .iter()
        .any(|k| flagged(&body[*k]))
        && !["stderr", "stdout"]
            .iter()
            .any(|k| body[*k].as_str().is_some_and(|s| FAILURE.is_match(s)))
}

pub fn before(name: &str, a: &Value) -> Result<(), String> {
    match name {
        "read_files" | "inspect_files" => {
            READS.lock().unwrap_or_else(|e| e.into_inner()).before(a)?
        }
        "start_long" | "run_short" | "job" => {
            let token = reserve(name, a)?;
            PENDING.with(|slot| slot.set(token));
        }
        _ => {}
    }
    Ok(())
}

pub fn after(name: &str, a: &Value, body: &Value) {
    match name {
        "batch_edit" if body["verified"] == true => {
            READS.lock().unwrap_or_else(|e| e.into_inner()).invalidate();
        }
        "read_files" | "inspect_files" | "search_files" | "edit_snapshot" => {
            let plan = READS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(name, a, body);
            DISPLAY.with(|slot| slot.set(plan));
        }
        "start_long" | "run_short" | "job" => {
            let Some(ticket) = PENDING.with(Cell::take) else {
                return;
            };
            let job = body["job_id"].as_str().or_else(|| a["job_id"].as_str());
            let passed = successful(body)
                && ticket.signature.is_some()
                && fingerprint(&ticket.cwd) == ticket.signature;
            TESTS.lock().unwrap_or_else(|e| e.into_inner()).finish(
                ticket,
                job,
                body["running"] == true,
                passed,
            );
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_slice_preview_and_repeated_ranges() {
        let mut reads = Reads::default();
        let mut a = json!({"cwd":env!("CARGO_MANIFEST_DIR"),"files":[{"path":"Cargo.toml"}]});
        a["agent_id"] = json!("reader");
        let mut body = json!({"exit_code":0,"files":[{"text":"a\n".repeat(300)}]});
        assert!(reads.record("read_files", &a, &body).cuts.is_empty());
        assert!(reads.before(&a).is_err());
        a["files"][0]["end"] = json!(300);
        assert!(reads.before(&a).is_err());
        a["files"][0]["end"] = Value::Null;
        body["files"][0]["text"] = json!("012345678\n".repeat(2560));
        assert!(reads.record("inspect_files", &a, &body).cuts.is_empty());
        a["files"][0]["end"] = json!(2560);
        assert!(reads.before(&a).is_err());
        a["files"][0]["end"] = Value::Null;
        a["focus_reason"] = json!("independent check");
        assert!(reads.before(&a).is_ok());
    }

    #[test]
    fn batch_preview_resumes_without_losing_version_or_blocking_incomplete_reads() {
        let mut reads = Reads::default();
        let a = json!({"cwd":env!("CARGO_MANIFEST_DIR"),"agent_id":"reader",
            "files":[{"path":"Cargo.toml","start":7},{"path":"Cargo.lock"}]});
        let mut body = json!({"exit_code":0,"version":"same","files":[
            {"text":"图\n".repeat(6200)},{"text":"b\n".repeat(3200)}]});
        DISPLAY.with(|slot| slot.set(reads.record("read_files", &a, &body)));
        display("read_files", &a, &mut body);
        assert_eq!(body["files"][0]["next_start"], 6007);
        assert_eq!(body["files"][1]["next_start"], 3001);
        assert_eq!(body["version"], "same");
        assert!(reads.before(&a).is_ok());
        let mut focused = a.clone();
        focused["focus_reason"] = json!("independent check");
        assert!(reads.record("read_files", &focused, &body).cuts.is_empty());
    }

    #[test]
    fn native_limit_retains_complete_lines_and_identifies_omitted_inputs() {
        let a = json!({"files":[{"path":"x","start":20},{"path":"y"}]});
        let mut body = json!({"truncated":true,"files":[{"text":"图\npart","truncated":true}]});
        display("inspect_files", &a, &mut body);
        assert_eq!(body["files"][0]["text"], "图\n");
        assert_eq!(body["files"][0]["next_start"], 21);
        assert_eq!(body["next_file_index"], 1);
        let a = json!({"files":[{"path":"x"}]});
        let mut body = json!({"truncated":true,"files":[{"text":"long","truncated":true}]});
        display("read_files", &a, &mut body);
        assert!(body["files"][0]["next_start"].is_null());
        assert!(body["files"][0]["read_hint"].is_string());
    }

    #[test]
    fn shared_readers_have_separate_slices_and_checkpoints() {
        let mut reads = Reads::default();
        let mut a = json!({"cwd":env!("CARGO_MANIFEST_DIR"),"files":[{"path":"Cargo.toml"}]});
        let body = json!({"exit_code":0,"files":[{"text":"data"}]});
        reads.record("read_files", &a, &body);
        assert!(reads.before(&a).is_ok());
        a["agent_id"] = json!("   ");
        assert!(reads.before(&a).is_ok());
        for id in ["first", "second"] {
            a["agent_id"] = json!(id);
            assert!(reads.before(&a).is_ok());
            assert_eq!(reads.record("read_files", &a, &body).checkpoint, None);
            assert!(reads.before(&a).is_err());
            assert_eq!(reads.record("search_files", &a, &body).checkpoint, None);
        }
        a["agent_id"] = Value::Null;
        assert!(reads.before(&a).is_ok());
        a["agent_id"] = json!(" first ");
        assert!(reads.before(&a).is_err());
        assert_eq!(reads.record("search_files", &a, &body).checkpoint, Some(3));
        a["focus_reason"] = json!("independent review");
        assert!(reads.before(&a).is_ok());
        a["focus_reason"] = Value::Null;
        reads.invalidate();
        assert!(reads.before(&a).is_ok());
        a["agent_id"] = json!("second");
        assert!(reads.before(&a).is_ok());
    }

    #[test]
    fn search_hint_requires_same_complete_results_and_never_blocks() {
        let mut reads = Reads::default();
        let mut a = json!({"cwd":env!("CARGO_MANIFEST_DIR"),"patterns":["term"],"agent_id":"a"});
        let mut body = json!({"exit_code":0,"matches":[]});
        let hint =
            |reads: &mut Reads, a: &Value, body: &Value| reads.record("search_files", a, body).hint;
        assert_eq!(hint(&mut reads, &a, &body), None);
        assert!(hint(&mut reads, &a, &body).unwrap().contains("empty"));
        assert!(reads.before(&a).is_ok());
        body["matches"] = json!([{"line":2,"text":"term"}]);
        assert_eq!(hint(&mut reads, &a, &body), None);
        assert!(hint(&mut reads, &a, &body).unwrap().contains("hits"));
        body["truncated"] = json!(true);
        assert_eq!(hint(&mut reads, &a, &body), None);
        body["truncated"] = json!(false);
        assert_eq!(hint(&mut reads, &a, &body), None);
        reads.invalidate();
        assert_eq!(hint(&mut reads, &a, &body), None);
        a["patterns"] = json!(["other"]);
        assert_eq!(hint(&mut reads, &a, &body), None);
        a["agent_id"] = json!("b");
        assert_eq!(hint(&mut reads, &a, &body), None);
        a["focus_reason"] = json!("independent review");
        assert_eq!(hint(&mut reads, &a, &body), None);
    }

    #[test]
    fn reader_history_is_bounded_and_expires() {
        let mut reads = Reads::default();
        let body = json!({"exit_code":0});
        for id in 0..=READER_LIMIT {
            reads.record("search_files", &json!({"agent_id":id.to_string()}), &body);
        }
        assert_eq!(reads.readers.len(), READER_LIMIT);
        for reader in reads.readers.values_mut() {
            reader.last = Instant::now().checked_sub(WINDOW);
        }
        reads.record("search_files", &json!({}), &body);
        assert_eq!(reads.readers.len(), 1);
        assert!(reads.readers.contains_key(&None));
    }

    #[test]
    fn only_clean_complete_checks_can_reserve_success() {
        assert!(FULL_FAST.is_match("pwsh -NoProfile -File tools/run_tests_fast.ps1 -Max 6"));
        assert!(FULL_FAST.is_match(r".\tools\run_tests_fast.ps1"));
        for args in [
            "-Tests unit.gd",
            "-Max 6 -ListOnly",
            "-tests:a.gd",
            "-ListOnly",
        ] {
            let cmd = format!("pwsh -File tools/run_tests_fast.ps1 {args}");
            assert!(!CHECK.is_match(&cmd) && !FULL_FAST.is_match(&cmd));
        }
        assert!(CHECK.is_match("python -m pytest tests/a.py"));
        assert!(CHECK.is_match("cargo test -q"));
        assert!(!CHECK.is_match("npm test && echo done"));
        assert!(!CHECK.is_match("npm run check-other"));
        assert!(successful(&json!({"exit_code":0,"stderr":"OK"})));
        assert!(!successful(
            &json!({"exit_code":0,"upstream_truncated":true})
        ));
        for signal in ["timed_out", "skipped", "truncated", "cancelled", "running"] {
            assert!(!successful(&json!({"exit_code":0,(signal):true})));
        }
        assert!(!successful(&json!({"exit_code":0,"stdout":"ERROR bad"})));
    }

    #[test]
    fn stale_job_cannot_release_new_reservation() {
        let mut tests = Tests::default();
        let ticket = Ticket {
            key: [1; 32],
            owner: 0,
            cwd: PathBuf::new(),
            signature: None,
        };
        let first = tests.reserve(ticket.clone(), 30, false).unwrap();
        tests.finish(first.clone(), Some("j"), true, false);
        assert!(tests.reserve(ticket.clone(), 30, false).is_err());
        let current = tests.reserve(ticket.clone(), 30, true).unwrap();
        tests.finish(first, Some("j"), false, false);
        assert!(tests.reserve(ticket.clone(), 30, false).is_err());
        tests.finish(current, None, false, true);
        assert!(tests.reserve(ticket, 30, false).is_err());
    }
}
