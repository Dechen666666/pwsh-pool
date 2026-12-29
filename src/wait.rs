//! Wait for any one condition against a single monotonic deadline.
use crate::files::{excluded, invalid, local_root};
use crate::pipeline::{fields, number};
use serde_json::{json, Value};
use std::{
    io,
    os::windows::{
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Threading::{OpenProcess, WaitForSingleObject},
};

type Res<T> = Result<T, String>;

struct FileWatch {
    root: PathBuf,
    name: String,
    last: Option<(u64, std::time::SystemTime, Instant)>,
}

impl FileWatch {
    fn new(cwd: &Value, file: &Value) -> Res<Self> {
        let name = file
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
        let root = local_root(cwd.as_str().ok_or("Missing cwd for file")?)?;
        Ok(Self {
            root,
            name,
            last: None,
        })
    }

    fn present(&mut self, newer: Option<u64>, stable: Duration) -> Res<bool> {
        let mut path = self.root.clone();
        // Missing components may appear as junctions between checks. Never read file contents.
        let mut parts = self.name.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            let meta = match path.symlink_metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.last = None;
                    return Ok(false);
                }
                Err(e) => return Err(e.to_string()),
            };
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err("No links or junctions".into());
            }
            let real = path.canonicalize().map_err(|e| e.to_string())?;
            let rel = real.strip_prefix(&self.root).map_err(|_| "Outside cwd")?;
            if rel.iter().any(|p| excluded(&p.to_string_lossy(), false)) {
                return Err("Excluded path".into());
            }
            if parts.peek().is_none() {
                let modified = meta.modified().map_err(|e| e.to_string())?;
                if !meta.is_file()
                    || newer.is_some_and(|ms| {
                        modified
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                            <= ms as u128
                    })
                {
                    self.last = None;
                    return Ok(false);
                }
                if let Some((size, stamp, since)) = self.last {
                    if size == meta.len() && stamp == modified {
                        return Ok(since.elapsed() >= stable);
                    }
                }
                self.last = Some((meta.len(), modified, Instant::now()));
                return Ok(stable.is_zero());
            }
            if !meta.is_dir() {
                return Err("Expected a directory in file path".into());
            }
        }
        Ok(false)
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
        ],
    )?;
    if args.get("file").is_none()
        && (args.get("newer_than_ms").is_some() || args.get("stable_ms").is_some())
    {
        return Err("File conditions require file".into());
    }
    let newer = args
        .get("newer_than_ms")
        .map(|v| v.as_u64().ok_or("Invalid file timestamp"))
        .transpose()?;
    let stable = Duration::from_millis(number(args.get("stable_ms"), 0, 0, 120000)? as u64);
    let ms = number(args.get("wait_ms"), 10_000, 0, 120_000)?;
    let deadline = start + Duration::from_millis(ms as u64);
    let job = args.get("job_id").map(job_id).transpose()?;
    let mut file = args
        .get("file")
        .map(|f| FileWatch::new(&args["cwd"], f))
        .transpose()?;
    let mut log = args.get("log").map(LogWatch::new).transpose()?;
    let process = args.get("pid").map(Process::new).transpose()?;
    if job.is_none() && file.is_none() && log.is_none() && process.is_none() {
        return Err("Provide job_id, file, log or pid".into());
    }

    let mut slice = Duration::ZERO;
    let mut result = loop {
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
            if file.present(newer, stable)? {
                break json!({"event":"file","file":file.name});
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

        let poll = Duration::from_millis(125);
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
