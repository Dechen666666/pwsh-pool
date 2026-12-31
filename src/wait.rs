//! Wait for any one condition against a single monotonic deadline.
use crate::files::{excluded, invalid, local_root};
use crate::pipeline::{fields, number};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ,
    },
    System::Threading::{OpenProcess, WaitForSingleObject},
};

type Res<T> = Result<T, String>;

#[derive(PartialEq)]
struct Sample {
    size: u64,
    modified: std::time::SystemTime,
    token: Option<String>,
}

struct FileWatch {
    root: PathBuf,
    name: String,
    prefix: String,
    baseline: bool,
    changed_from: Option<String>,
    nonempty: bool,
    last: Option<(Sample, Instant)>,
}

fn transient(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(32 | 33))
}

impl FileWatch {
    fn new(args: &Value) -> Res<Self> {
        let name = args["file"]
            .as_str()
            .ok_or("Expected a file name")?
            .replace('\\', "/");
        if name.chars().count() > 360
            || name
                .split('/')
                .any(|s| s.is_empty() || invalid(s) || excluded(s, false))
        {
            return Err("Expected a safe relative file path".into());
        }
        let root = local_root(args["cwd"].as_str().ok_or("Missing cwd for file")?)?;
        let path = root.join(&name);
        let key = format!("{:x}", Sha256::digest(path.to_string_lossy().as_bytes()));
        let prefix = format!("f1:{:.16}:", key);
        let changed_from = args
            .get("changed_from")
            .map(|value| {
                let token = value.as_str().ok_or("Expected file_token")?;
                let digest = token.strip_prefix(&prefix).ok_or("Wrong file_token path")?;
                if digest != "missing"
                    && (digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err("Invalid file_token");
                }
                Ok(token.to_ascii_lowercase())
            })
            .transpose()?;
        let flag = |key: &str| match args.get(key) {
            Some(value) => value.as_bool().ok_or("Expected a boolean file option"),
            None => Ok(false),
        };
        Ok(Self {
            root,
            name,
            prefix,
            baseline: flag("file_baseline")?,
            changed_from,
            nonempty: flag("nonempty")?,
            last: None,
        })
    }

    // Verify the actual handle before reading. Keep ordinary file waits metadata-only.
    fn digest(&self, path: &Path, size: u64, deadline: Option<Instant>) -> Res<Option<String>> {
        const LIMIT: u64 = 64 * 1024 * 1024;
        if size > LIMIT {
            return Err("Content comparison limited to 64 MiB".into());
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if transient(&e) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let stamp = crate::transaction::read_stamp(&file, path)?;
        let mut hash = Sha256::new();
        let mut buf = [0; 32768];
        let mut n = 0;
        loop {
            if deadline.is_some_and(|end| Instant::now() >= end)
                || crate::background::interrupt() == Some(true)
            {
                return Ok(None);
            }
            let len = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(len) => len,
                Err(e) if transient(&e) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            n += len as u64;
            if n > size {
                return Ok(None);
            }
            hash.update(&buf[..len]);
        }
        // Only probe sharing at the end so hashing never holds up the producer.
        // A still-open writer or an atomic replacement invalidates this observation.
        let probe = match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if transient(&e) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        if n != size || crate::transaction::read_stamp(&probe, path)? != stamp {
            return Ok(None);
        }
        Ok(Some(format!("{}{:x}", self.prefix, hash.finalize())))
    }

    fn sample(&self, newer: Option<u64>, deadline: Option<Instant>) -> Res<Option<Sample>> {
        let mut path = self.root.clone();
        // Recheck all components on each observation, including short aliases.
        let mut parts = self.name.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            let meta = match path.symlink_metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) if !self.baseline && transient(&e) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err("No links or junctions".into());
            }
            let real = match path.canonicalize() {
                Ok(real) => real,
                Err(e) if !self.baseline && transient(&e) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            let rel = real.strip_prefix(&self.root).map_err(|_| "Outside cwd")?;
            if crate::files::memory_protected(&real)
                || rel.iter().any(|p| excluded(&p.to_string_lossy(), false))
            {
                return Err("Excluded path".into());
            }
            if parts.peek().is_none() {
                if !meta.is_file() && (self.baseline || self.changed_from.is_some()) {
                    return Err("Expected a regular file".into());
                }
                let modified = meta.modified().map_err(|e| e.to_string())?;
                if !meta.is_file()
                    || (self.nonempty && meta.len() == 0)
                    || newer.is_some_and(|ms| {
                        modified
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                            <= ms as u128
                    })
                {
                    return Ok(None);
                }
                let token = if self.baseline || self.changed_from.is_some() {
                    let Some(value) = self.digest(&real, meta.len(), deadline)? else {
                        if self.baseline {
                            return Err("File busy or changed during baseline".into());
                        }
                        return Ok(None);
                    };
                    if self.changed_from.as_ref() == Some(&value) {
                        return Ok(None);
                    }
                    Some(value)
                } else {
                    None
                };
                return Ok(Some(Sample {
                    size: meta.len(),
                    modified,
                    token,
                }));
            }
            if !meta.is_dir() {
                return Err("Expected a directory in file path".into());
            }
        }
        Ok(None)
    }

    fn poll(
        &mut self,
        newer: Option<u64>,
        stable: Duration,
        deadline: Option<Instant>,
    ) -> Res<Option<Value>> {
        let sample = self.sample(newer, deadline)?;
        if self.baseline {
            let exists = sample.is_some();
            let token = sample
                .and_then(|s| s.token)
                .unwrap_or_else(|| format!("{}missing", self.prefix));
            return Ok(Some(json!({"event":"file_baseline","file":self.name,
                "exists":exists,"file_token":token})));
        }
        let Some(sample) = sample else {
            self.last = None;
            return Ok(None);
        };
        let now = Instant::now();
        if self.last.as_ref().is_none_or(|(s, _)| *s != sample) {
            self.last = Some((sample, now));
        }
        let (current, since) = self.last.as_ref().unwrap();
        if now.duration_since(*since) < stable || deadline.is_some_and(|end| *since + stable > end)
        {
            return Ok(None);
        }
        let mut event = json!({"event":"file","file":self.name});
        if let Some(token) = &current.token {
            event["file_token"] = json!(token);
            event["size"] = json!(current.size);
        }
        Ok(Some(event))
    }
}

struct Process {
    pid: u32,
    handle: Option<OwnedHandle>,
}

impl Process {
    fn new(pid: &Value) -> Res<Self> {
        let pid = number(Some(pid), 0, 1, u32::MAX as usize)? as u32;
        // SAFETY: request only the right to wait. Own the non-inheritable handle for
        // the entire call, so PID reuse cannot switch the object being watched.
        const SYNCHRONIZE: u32 = 0x0010_0000;
        let raw = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        let handle = if raw.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32) {
                return Err(error.to_string());
            }
            None // Already gone. Access denied is an error, not an exit.
        } else {
            // SAFETY: OpenProcess returned a new, non-null handle.
            Some(unsafe { OwnedHandle::from_raw_handle(raw) })
        };
        Ok(Self { pid, handle })
    }

    fn exited(&self, wait: Duration) -> Res<bool> {
        let Some(handle) = &self.handle else {
            return Ok(true);
        };
        // SAFETY: handle stays open for this wait, bounded by the 120 s request limit.
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), wait.as_millis() as u32) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error().to_string()),
        }
    }
}

fn job_id(v: &Value) -> Res<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 128)
        .ok_or_else(|| "Invalid job_id".into())
}

struct LogWatch {
    request: Value,
    overlap: u64,
}

impl LogWatch {
    fn new(log: &Value) -> Res<Self> {
        fields(log, &["job_id", "stream", "search", "offset"])?;
        let id = job_id(&log["job_id"])?;
        let stream = match log.get("stream") {
            None => "stdout",
            Some(s) if s == "stdout" => "stdout",
            Some(s) if s == "stderr" => "stderr",
            _ => return Err("Invalid log stream".into()),
        };
        let needle = log["search"]
            .as_str()
            .filter(|s| (1..=4096).contains(&s.len()))
            .ok_or("Expected 1..4096 UTF-8 bytes for log search")?;
        let offset = number(log.get("offset"), 0, 0, usize::MAX)?;
        Ok(Self {
            request: json!({"action":"log","job_id":id,"stream":stream,
                "offset":offset,"search":needle,"length":1}),
            overlap: (needle.len() - 1) as u64,
        })
    }

    fn poll(&mut self, call: &mut impl FnMut(&Value) -> Res<Value>) -> Res<Option<Value>> {
        let page = call(&self.request)?;
        let Some(found) = page["matched"].as_bool() else {
            return Err("Cannot inspect job log. Check job_id and offset".into());
        };
        if found {
            return Ok(Some(json!({"event":"log","job_id":self.request["job_id"],
                "stream":self.request["stream"],"offset":page["offset"],
                "truncated":page["truncated"]})));
        }
        if page["truncated"] == true {
            return Err("Job log incomplete, cannot confirm absence of match".into());
        }
        let end = page["stored_bytes"].as_u64().ok_or("Missing log length")?;
        // Rescan just enough to detect a literal split between writes. The log
        // reader rounds the byte offset back to a UTF-8 boundary.
        let offset = self.request["offset"].as_u64().unwrap();
        self.request["offset"] = json!(offset.max(end.saturating_sub(self.overlap)));
        Ok(None)
    }
}

fn tail(value: &Value) -> String {
    let text = value.as_str().unwrap_or("");
    let start = text.char_indices().rev().nth(1023).map_or(0, |(i, _)| i);
    text[start..].to_owned()
}

fn wait(args: &Value, mut call: impl FnMut(&Value) -> Res<Value>) -> Res<Value> {
    let start = Instant::now();
    fields(
        args,
        &[
            "job_id",
            "cwd",
            "file",
            "log",
            "pid",
            "wait_ms",
            "newer_than_ms",
            "stable_ms",
            "file_baseline",
            "changed_from",
            "nonempty",
        ],
    )?;
    if args.get("file").is_none()
        && [
            "newer_than_ms",
            "stable_ms",
            "file_baseline",
            "changed_from",
            "nonempty",
        ]
        .iter()
        .any(|key| args.get(*key).is_some())
    {
        return Err("File conditions require file".into());
    }
    if args["file_baseline"] == true
        && [
            "job_id",
            "log",
            "pid",
            "newer_than_ms",
            "stable_ms",
            "changed_from",
            "nonempty",
        ]
        .iter()
        .any(|key| args.get(*key).is_some())
    {
        return Err("Capture file_baseline separately from wait conditions".into());
    }
    let newer = args
        .get("newer_than_ms")
        .map(|v| v.as_u64().ok_or("Invalid file timestamp"))
        .transpose()?;
    let stable = Duration::from_millis(number(args.get("stable_ms"), 0, 0, 120000)? as u64);
    let ms = number(args.get("wait_ms"), 10_000, 0, 120_000)?;
    let deadline = start + Duration::from_millis(ms as u64);
    let job = args.get("job_id").map(job_id).transpose()?;
    let mut file = args.get("file").map(|_| FileWatch::new(args)).transpose()?;
    let mut log = args.get("log").map(LogWatch::new).transpose()?;
    let process = args.get("pid").map(Process::new).transpose()?;
    if job.is_none() && file.is_none() && log.is_none() && process.is_none() {
        return Err("Provide job_id, file, log or pid".into());
    }

    // A job's condition variable wakes on completion, including jobs already
    // finished. Mixed watches still check all other conditions before blocking.
    let mut slice = if job.is_some() && file.is_none() && log.is_none() && process.is_none() {
        deadline.saturating_duration_since(Instant::now())
    } else {
        Duration::ZERO
    };
    let mut result = loop {
        if let Some(cancelled) = crate::background::interrupt() {
            if cancelled {
                return Err("Wait cancelled".into());
            }
            slice = slice.min(Duration::from_millis(125));
        }
        if let Some(id) = job {
            let status = call(&json!({"job_id":id,"wait_ms":slice.as_millis()}))?;
            match status["running"].as_bool() {
                Some(false) => {
                    break json!({"event":"job","job_id":id,"running":false,
                        "stdout_tail":tail(&status["stdout"]),"stderr_tail":tail(&status["stderr"]),
                        "exit_code":status["exit_code"],"cancelled":status["cancelled"],
                        "job_timed_out":status["timed_out"],"truncated":status["truncated"]});
                }
                Some(true) => {}
                None => return Err("Cannot inspect job. Check job_id".into()),
            }
        }
        if let Some(file) = &mut file {
            let limit = (ms > 0 && !file.baseline).then_some(deadline);
            if let Some(hit) = file.poll(newer, stable, limit)? {
                break hit;
            }
        }
        if let Some(log) = &mut log {
            if let Some(hit) = log.poll(&mut call)? {
                break hit;
            }
        }
        if let Some(process) = &process {
            if process.exited(Duration::ZERO)? {
                break json!({"event":"process","pid":process.pid});
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break json!({"event":null});
        }
        if left.as_millis() == 0 {
            thread::sleep(left);
            slice = Duration::ZERO;
            continue;
        }
        // Block once per cycle. With a single waitable object no polling is needed

        let mut poll = Duration::from_millis(125);
        if let Some((_, since)) = file.as_ref().and_then(|f| f.last.as_ref()) {
            poll = poll.min(stable.saturating_sub(since.elapsed()));
        }
        if job.is_some() {
            slice = if file.is_some() || log.is_some() || process.is_some() {
                left.min(poll)
            } else {
                left
            };
        } else if let Some(process) = &process {
            let delay = if file.is_some() || log.is_some() {
                left.min(poll)
            } else {
                left
            };
            let delay = if crate::background::interrupt().is_some() {
                delay.min(Duration::from_millis(125))
            } else {
                delay
            };
            if process.exited(delay)? {
                break json!({"event":"process","pid":process.pid});
            }
        } else {
            thread::sleep(left.min(poll));
        }
    };
    let matched = !result["event"].is_null();
    result["ok"] = json!(true);
    result["matched"] = json!(matched);
    result["timed_out"] = json!(!matched);
    result["elapsed_ms"] = json!(start.elapsed().as_millis());
    Ok(result)
}

// Only user-facing calls count. Internal checks (e.g. a mixed file + job watch)
// can sample many times per request. Keep no job IDs, paths or output.
#[derive(Default)]
struct Polls {
    last: Option<Instant>,
    reminded: bool,
}

impl Polls {
    fn hint(&mut self, now: Instant, short: bool) -> Option<&'static str> {
        let previous = self.last.replace(now);
        if previous.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_secs(5)) {
            self.reminded = false;
            return Some(
                "只做必要且不依赖结果的工作，否则等原目标。多任务用 collect_jobs，勿重交。",
            );
        }
        if short && !self.reminded {
            self.reminded = true;
            return Some("停止短轮询。确需等待时增大 wait_ms，完成即返回。");
        }
        None
    }
}

pub(crate) fn advise(name: &str, args: &Value, body: &mut Value) {
    static POLLS: std::sync::Mutex<Polls> = std::sync::Mutex::new(Polls {
        last: None,
        reminded: false,
    });
    if body["ok"] == false || body["cancelled"] == true {
        return;
    }
    let pending = match name {
        "start_long" | "run_short" => body["running"] == true,
        "run_batch" | "collect_jobs" => body["counts"]["running"].as_u64().unwrap_or(0) > 0,
        "job" => body["running"] == true && args["action"] != "log" && args["action"] != "cancel",
        "wait_for" => body["matched"] == false && body["timed_out"] == true,
        _ => return,
    };
    if !pending {
        return;
    }
    if matches!(name, "run_short" | "start_long" | "run_batch") {
        body["wait_hint"] = json!(
            "先做独立工作（仅限必要项），否则用原 job_id 等待。多项用 collect_jobs，勿重交。"
        );
        return;
    }
    let default_ms = if name == "job" { 0 } else { 10_000 };
    let short = args["wait_ms"].as_u64().unwrap_or(default_ms) <= 1_000;
    if let Ok(mut polls) = POLLS.lock() {
        if let Some(hint) = polls.hint(Instant::now(), short) {
            body["wait_hint"] = json!(hint);
        }
    }
}

pub fn dispatch(args: &Value) -> Res<Value> {
    wait(args, |request| {
        let result = crate::shell::dispatch("job", request)?;
        if request["action"] != "log" && result["running"] == false {
            crate::guard::before("job", request)?;
            crate::guard::after("job", request, &result);
        }
        Ok(result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_conditions_before_waiting() {
        for args in [
            json!({}),
            json!({"job_id":"j","wait_ms":120001}),
            json!({"pid":0}),
            json!({"pid":-2}),
            json!({"log":{"job_id":"j","search":""}}),
            json!({"log":{"job_id":"j","search":"x","action":"cancel"}}),
            json!({"log":{"job_id":"j","search":"x","stream":"bad"}}),
        ] {
            assert!(wait(&args, |_| panic!()).is_err());
        }
    }

    #[test]
    fn only_regular_local_files() {
        let cwd = env!("CARGO_MANIFEST_DIR");
        for file in [
            "../file",
            "missing/../file",
            r"C:\file",
            r"\\host\share",
            ".env.local",
            "missing/auth.json",
            "a:stream",
            "a/.ssh/id_rsa",
        ] {
            assert!(dispatch(&json!({"cwd":cwd,"file":file,"wait_ms":0})).is_err());
        }
        let args = json!({"cwd":cwd,"file":"Cargo.toml","wait_ms":0,"job_id":"pending"});
        let hit = wait(&args, |_| Ok(json!({"running":true}))).unwrap();
        assert_eq!(hit["event"], "file");
        assert_eq!(hit["matched"], true);
        let dir = dispatch(&json!({"cwd":cwd,"file":"src","wait_ms":0})).unwrap();
        assert_eq!(dir["timed_out"], true);
        assert_eq!(dir["matched"], false);
    }

    #[test]
    fn external_wait_hints_are_bounded_and_leave_completed_jobs_alone() {
        let mut polls = Polls::default();
        let t = Instant::now();
        assert!(polls.hint(t, true).unwrap().contains("collect_jobs"));
        assert!(polls.hint(t, true).unwrap().contains("wait_ms"));
        assert!(polls.hint(t, true).is_none());
        assert!(polls.hint(t + Duration::from_secs(6), false).is_some());

        let mut pending = json!({"running":true,"job_id":"example","exit_code":null});
        advise("start_long", &json!({}), &mut pending);
        assert!(pending["wait_hint"].is_string());
        assert_eq!(pending["job_id"], "example");
        assert!(pending["exit_code"].is_null());
        let mut done = json!({"running":false,"exit_code":3});
        advise("job", &json!({}), &mut done);
        assert_eq!(done, json!({"running":false,"exit_code":3}));
    }

    #[test]
    fn single_job_starts_with_a_blocking_wait() {
        let result = wait(&json!({"job_id":"j","wait_ms":30_000}), |req| {
            assert!(req["wait_ms"]
                .as_u64()
                .is_some_and(|ms| ms > 0 && ms <= 30_000));
            Ok(json!({"running":false,"exit_code":0}))
        })
        .unwrap();
        assert_eq!(result["matched"], true);
    }

    #[test]
    fn timeout_and_completion_are_distinct() {
        let args = json!({"job_id":"j","wait_ms":0});
        let done = wait(&args, |_| {
            Ok(json!({"running":false,"exit_code":3,"stdout":"hidden"}))
        })
        .unwrap();
        assert_eq!(done["event"], "job");
        assert_eq!(done["exit_code"], 3);
        assert_eq!(done["timed_out"], false);
        assert!(done.get("stdout").is_none());
        assert!(wait(&args, |_| Ok(json!({"exit_code":-1}))).is_err());
        let pending = wait(&args, |req| {
            assert_eq!(req["wait_ms"], 0);
            Ok(json!({"running":true}))
        })
        .unwrap();
        assert_eq!(pending["timed_out"], true);
        let current = dispatch(&json!({"pid":std::process::id(),"wait_ms":0})).unwrap();
        assert_eq!(current["matched"], false);
    }

    #[test]
    fn log_overlap_and_no_content_echo() {
        let mut log = LogWatch::new(&json!({"job_id":"j","search":"abc","offset":2})).unwrap();
        let miss = log
            .poll(&mut |_| Ok(json!({"matched":false,"stored_bytes":8})))
            .unwrap();
        assert!(miss.is_none());
        let hit = log
            .poll(&mut |req| {
                assert_eq!(req["action"], "log");
                assert_eq!(req["offset"], 6);
                Ok(json!({"matched":true,"offset":6,"text":"hidden"}))
            })
            .unwrap()
            .unwrap();
        assert_eq!(hit["event"], "log");
        assert_eq!(hit["offset"], 6);
        assert!(hit.get("text").is_none());
    }
}
