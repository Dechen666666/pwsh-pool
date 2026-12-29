//! One shell supervisor per stdio server. Job handles are never inherited.
use crate::{assets, routing};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const CAP: usize = 16384;
const PWSH: &str = r"C:\Program Files\PowerShell\7\pwsh.exe";
const BASH_SINGLE: &str = r#"
IFS= read -r -d '' dir && IFS= read -r -d '' cmd && builtin cd -- "$dir" || exit 125
builtin eval "$cmd" </dev/null
"#;
const TTL: Duration = Duration::from_secs(600);
type Reply = Result<Value, String>;
pub(crate) type Tree = Arc<Mutex<Option<OwnedHandle>>>;
static CHILDREN: Mutex<Vec<Weak<Mutex<Option<OwnedHandle>>>>> = Mutex::new(Vec::new());
static STOPPING: AtomicBool = AtomicBool::new(false);
static JOBS: Mutex<VecDeque<(String, Arc<Task>)>> = Mutex::new(VecDeque::new());
static ISOLATED: Gate = Gate::new();
static PS: OnceLock<Pool> = OnceLock::new();
static BASH: OnceLock<Pool> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ms(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 100_000.0).round() / 100.0
}

fn failure(message: &str) -> Value {
    json!({"exit_code":-1,"stdout":"","stderr":message,"truncated":false})
}

pub(crate) fn close_tree(tree: &Tree) {
    // The last (non-inheritable) handle is protected by a mutex so that
    // cancellation, timeout, disconnect, and normal completion can race safely.
    drop(lock(tree).take());
}

pub(crate) fn attach(child: &Child) -> io::Result<OwnedHandle> {
    // SAFETY: new unnamed job with default security and one owner. The supplied
    // limits and the child's live process handle outlive both synchronous calls.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

fn excluded(key: &str, bash: bool) -> bool {
    let k = key.to_ascii_uppercase();
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "DATABASE_URL",
        "CONNECTION_STRING",
        "_DSN",
        "PASSWORD",
        "CREDENTIAL",
        "COOKIE",
        "AUTH",
    ]
    .iter()
    .any(|p| k.contains(*p))
        || (bash
            && (k.starts_with("BASH_FUNC_")
                || matches!(
                    k.as_str(),
                    "BASH_ENV"
                        | "ENV"
                        | "SHELLOPTS"
                        | "BASHOPTS"
                        | "CDPATH"
                        | "BASH_XTRACEFD"
                        | "PS4"
                )))
}

struct Process {
    child: Child,
    tree: Tree,
}

impl Process {
    fn spawn(shell: &str, pooled: bool) -> Result<Self, String> {
        let bash = shell == "bash";
        let root = assets();
        let mut cmd = if bash {
            let exe = Path::new(routing::bash_exe());
            let mut cmd = Command::new(exe);
            cmd.args([
                "--noprofile",
                "--norc",
                "-c",
                if pooled {
                    routing::bash_worker()
                } else {
                    BASH_SINGLE
                },
            ]);
            let dir = exe.parent().ok_or("Invalid Bash path")?;
            let git = exe.ancestors().nth(3).ok_or("Invalid Git path")?;
            let mut path = OsString::from(dir);
            path.push(";");
            path.push(git.join("cmd"));
            path.push(";");
            path.push(env::var_os("PATH").unwrap_or_default());
            cmd.env("PATH", path)
                .env("LC_ALL", "C.UTF-8")
                .env("BASH_ENV", "")
                .env("ENV", "");
            cmd
        } else {
            let mut cmd = Command::new(PWSH);
            // The trusted bootstrap is part of the binary. Requests remain on stdin.
            let script = if pooled {
                include_str!("../worker.ps1")
            } else {
                include_str!("../isolated.ps1")
            };
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                .arg(script.trim_start_matches('\u{feff}'));
            cmd
        };
        for (key, _) in env::vars_os() {
            if excluded(&key.to_string_lossy(), bash) {
                cmd.env_remove(key);
            }
        }
        let mut child = cmd
            .current_dir(root)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if pooled && !bash {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .spawn()
            .map_err(|e| e.to_string())?;
        // Only fixed readers run until assignment succeeds. Never send a request
        // to a shell that couldn't be assigned to its private Job Object.
        let job = match attach(&child) {
            Ok(job) => job,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Cannot assign child to job: {e}"));
            }
        };
        let tree = Arc::new(Mutex::new(Some(job)));
        let proc = Self { child, tree };
        let mut list = lock(&CHILDREN);
        if STOPPING.load(Ordering::Acquire) {
            return Err("Connection closing".into());
        }
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&proc.tree));
        Ok(proc)
    }

    fn send(&mut self, data: &[u8]) -> io::Result<()> {
        let input = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        input.write_all(data)?;
        input.flush()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        close_tree(&self.tree);
        self.child.stdin.take();
        let _ = self.child.wait();
    }
}

// Enforce a wall-clock deadline even when a pipe read or write is blocked.
// The caller joins the watchdog before a successful worker can be reused.
pub(crate) fn timed<T>(tree: &Tree, deadline: Instant, f: impl FnOnce() -> T) -> Option<T> {
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<()>();
        let timer = scope.spawn(move || {
            if matches!(
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                close_tree(tree);
                true
            } else {
                false
            }
        });
        let result = f();
        drop(tx);
        if timer.join().unwrap_or(true) {
            None
        } else {
            Some(result)
        }
    })
}

#[derive(Default)]
struct Capture(Vec<u8>);

impl Capture {
    fn push(&mut self, buf: &[u8]) {
        let count = (CAP + 1 - self.0.len()).min(buf.len());
        self.0.extend_from_slice(&buf[..count]);
    }
    fn cut(&self) -> bool {
        self.0.len() > CAP
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0[..CAP.min(self.0.len())]).into_owned()
    }
}

fn line(reader: &mut impl BufRead, limit: u64) -> io::Result<Vec<u8>> {
    let mut row = Vec::new();
    reader.take(limit).read_until(b'\n', &mut row)?;
    if row.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Worker closed or invalid response",
        ));
    }
    if row.last() == Some(&b'\r') {
        row.pop();
    }
    Ok(row)
}

// Bash may emit NULs and arbitrarily long lines. Match the full per-request
// marker across buffers, draining both streams even after the output cap.
fn frame(reader: &mut impl BufRead, marker: &[u8]) -> io::Result<(Capture, Vec<u8>)> {
    let mut body = Capture::default();
    let mut n = 0;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut used = 0;
        while used < buf.len() {
            if n == 0 {
                let end = buf[used..]
                    .iter()
                    .position(|&v| v == 0)
                    .map_or(buf.len(), |p| used + p);
                body.push(&buf[used..end]);
                used = end;
                if used == buf.len() {
                    break;
                }
            }
            if buf[used] == marker[n] {
                used += 1;
                n += 1;
                if n == marker.len() {
                    break;
                }
            } else {
                body.push(&marker[..n]);
                n = 0;
            }
        }
        reader.consume(used);
        if n == marker.len() {
            return Ok((body, line(reader, 32)?));
        }
    }
}

struct Worker {
    proc: Process,
    out: BufReader<ChildStdout>,
    err: Option<BufReader<ChildStderr>>,
    last: Instant,
}

impl Worker {
    fn new(shell: &str) -> Result<Self, String> {
        let mut proc = Process::spawn(shell, true)?;
        let mut out = BufReader::new(
            proc.child
                .stdout
                .take()
                .ok_or("Worker stdout unavailable")?,
        );
        let err = proc.child.stderr.take().map(BufReader::new);
        if shell == "powershell" {
            let ready = timed(&proc.tree, Instant::now() + Duration::from_secs(8), || {
                line(&mut out, 32)
            });
            if !matches!(ready,Some(Ok(ref s)) if s==b"ready") {
                return Err("PowerShell worker failed to initialize".into());
            }
        }
        Ok(Self {
            proc,
            out,
            err,
            last: Instant::now(),
        })
    }

    fn request(&mut self, data: &[u8]) -> io::Result<Value> {
        if let Some(err) = &mut self.err {
            let key = Uuid::new_v4().simple().to_string();
            let marker = format!("\0{key}:");
            let mut packet = Vec::with_capacity(key.len() + 1 + data.len());
            packet.extend_from_slice(key.as_bytes());
            packet.push(0);
            packet.extend_from_slice(data);
            self.proc.send(&packet)?;
            let out = &mut self.out;
            let (stdout, stderr) = thread::scope(|scope| {
                let task = scope.spawn(|| frame(err, marker.as_bytes()));
                let result = frame(out, marker.as_bytes());
                (
                    result,
                    task.join()
                        .unwrap_or_else(|_| Err(io::ErrorKind::BrokenPipe.into())),
                )
            });
            let (stdout, code) = stdout?;
            let (stderr, tail) = stderr?;
            let status = std::str::from_utf8(&code)
                .ok()
                .and_then(|s| s.parse::<i32>().ok());
            if !tail.is_empty() || status.is_none() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(
                json!({"exit_code":status,"stdout":stdout.text(),"stderr":stderr.text(),
                      "truncated":stdout.cut() || stderr.cut()}),
            )
        } else {
            self.proc.send(data)?;
            let row = line(&mut self.out, 256 * 1024)?;
            serde_json::from_slice(&row).map_err(Into::into)
        }
    }
}

#[derive(Default)]
struct Slots {
    busy: [bool; 2],
    hot: [bool; 2],
    preheating: bool,
}

impl Slots {
    fn next(&self, expand: bool) -> Option<usize> {
        if self.preheating {
            return None;
        }
        let mut free = (0..2).filter(|&i| !self.busy[i]);
        if let Some(i) = free.clone().find(|&i| self.hot[i]) {
            return Some(i);
        }
        // Let a short request release its worker before paying for a second
        // shell. Concurrent cold starts and isolated calls have no grace period.
        if !expand && self.hot.contains(&true) {
            return None;
        }
        free.next()
    }
}

struct Gate {
    slots: Mutex<Slots>,
    available: Condvar,
}

struct Lease<'a> {
    gate: &'a Gate,
    index: usize,
    hot: bool,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut slots = lock(&self.gate.slots);
        slots.hot[self.index] = self.hot;
        slots.busy[self.index] = false;
        let preheated = std::mem::take(&mut slots.preheating);
        drop(slots);
        if preheated {
            self.gate.available.notify_all();
        } else {
            self.gate.available.notify_one();
        }
    }
}

impl Gate {
    const fn new() -> Self {
        Self {
            slots: Mutex::new(Slots {
                busy: [false; 2],
                hot: [false; 2],
                preheating: false,
            }),
            available: Condvar::new(),
        }
    }

    fn reserve(&self, slots: &mut Slots, index: usize) -> Lease<'_> {
        slots.busy[index] = true;
        Lease {
            gate: self,
            index,
            hot: false,
        }
    }

    fn preheat(&self) -> Option<Lease<'_>> {
        let mut slots = lock(&self.slots);
        if slots.busy.contains(&true) || slots.hot.contains(&true) {
            return None;
        }
        slots.preheating = true;
        Some(self.reserve(&mut slots, 0))
    }

    fn acquire(&self, until: Instant, grace: Duration) -> Result<Lease<'_>, String> {
        let expand_at = until.min(Instant::now() + grace);
        let mut slots = lock(&self.slots);
        loop {
            let now = Instant::now();
            if now >= until {
                self.available.notify_one();
                return Err("Queue deadline exceeded; not retried".into());
            }
            if let Some(i) = slots.next(now >= expand_at) {
                return Ok(self.reserve(&mut slots, i));
            }
            let wake = if now < expand_at && !slots.preheating && slots.busy.contains(&false) {
                expand_at
            } else {
                until
            };
            slots = self
                .available
                .wait_timeout(slots, wake.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

struct Pool {
    gate: Gate,
    slots: [Mutex<Option<Worker>>; 2],
}
impl Pool {
    fn new() -> Self {
        Self {
            gate: Gate::new(),
            slots: [Mutex::new(None), Mutex::new(None)],
        }
    }

    fn exchange(&self, shell: &str, data: &[u8], limit: Duration, until: Instant) -> Reply {
        let grace = Duration::from_millis(if shell == "bash" { 12 } else { 25 });
        let lease = self.gate.acquire(until, grace)?;
        self.use_slot(lease, shell, data, limit, until)
    }

    fn use_slot(
        &self,
        mut lease: Lease<'_>,
        shell: &str,
        data: &[u8],
        limit: Duration,
        until: Instant,
    ) -> Reply {
        let mut slot = lock(&self.slots[lease.index]);
        if !matches!(
            slot.as_mut().map(|w| w.proc.child.try_wait()),
            Some(Ok(None))
        ) {
            slot.take();
            *slot = Some(Worker::new(shell)?);
        }
        let worker = slot.as_mut().ok_or("Missing shell worker")?;
        lease.hot = true;
        let pid = worker.proc.child.id();
        let tree = worker.proc.tree.clone();
        let deadline = until.min(Instant::now() + limit);
        if Instant::now() >= deadline {
            return Err("Queue deadline exceeded; not retried".into());
        }
        let response = timed(&tree, deadline, || worker.request(data));
        worker.last = Instant::now();
        let mut output = match response {
            Some(Ok(obj)) if obj.is_object() => obj,
            other => {
                let timeout = other.is_none();
                lease.hot = false;
                slot.take();
                let mut err = failure(if timeout {
                    "Worker deadline exceeded; not retried"
                } else {
                    "Worker interrupted; check effects before retry"
                });
                err["timed_out"] = json!(timeout);
                err
            }
        };
        output["mode"] = json!("pool");
        output["shell"] = json!(shell);
        output["pid"] = json!(pid);
        if output.get("timed_out").is_none() {
            output["timed_out"] = json!(false);
        }
        Ok(output)
    }

    fn retire(&self, all: bool) {
        for (i, slot) in self.slots.iter().enumerate() {
            if let Ok(mut w) = slot.try_lock() {
                let ttl = if i == 0 {
                    TTL
                } else {
                    Duration::from_secs(120)
                };
                if all || w.as_ref().is_some_and(|v| v.last.elapsed() > ttl) {
                    let mut slots = lock(&self.gate.slots);
                    if !slots.busy[i] {
                        slots.hot[i] = false;
                        let retired = w.take();
                        drop(slots);
                        drop(w);
                        drop(retired);
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct Status {
    out: Capture,
    err: Capture,
    exited: bool,
    done: Option<(Instant, i32)>,
    flag: &'static str,
}
struct Task {
    started: Instant,
    pid: u32,
    shell: &'static str,
    tree: Tree,
    status: Mutex<Status>,
    changed: Condvar,
}

impl Task {
    fn spawn(shell: &'static str) -> Result<(Arc<Self>, Process), String> {
        let proc = Process::spawn(shell, false)?;
        let task = Self {
            started: Instant::now(),
            pid: proc.child.id(),
            shell,
            tree: proc.tree.clone(),
            status: Mutex::new(Status::default()),
            changed: Condvar::new(),
        };
        Ok((Arc::new(task), proc))
    }
    fn capture(&self, mut input: impl Read, stderr: bool) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        loop {
            match input.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    let mut s = lock(&self.status);
                    if stderr {
                        s.err.push(&buf[..n])
                    } else {
                        s.out.push(&buf[..n])
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn finish(&self, code: i32, flag: &'static str) {
        let mut s = lock(&self.status);
        if s.flag.is_empty() {
            s.flag = flag;
        }
        s.done = Some((Instant::now(), code));
        self.changed.notify_all();
    }

    fn drive(&self, mut proc: Process, data: &[u8], deadline: Instant) {
        let stdout = proc.child.stdout.take();
        let stderr = proc.child.stderr.take();
        let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
            drop(proc);
            self.finish(-1, "failed");
            return;
        };
        let exit = thread::scope(|scope| {
            let out = scope.spawn(|| self.capture(stdout, false));
            let err = scope.spawn(|| self.capture(stderr, true));
            let result = timed(&self.tree, deadline, || {
                proc.send(data)?;
                proc.child.stdin.take();
                let status = proc.child.wait();
                lock(&self.status).exited = true;
                status
            });
            // The direct process may leave a detached grandchild holding its
            // stdout pipe. Close the job first, then join both drain threads.
            drop(proc);
            if !matches!(out.join(), Ok(Ok(()))) || !matches!(err.join(), Ok(Ok(()))) {
                if result.is_some() {
                    return Some(Err(io::ErrorKind::BrokenPipe.into()));
                }
            }
            result
        });
        match exit {
            None => self.finish(-1, "timeout"),
            Some(Err(_)) => self.finish(-1, "failed"),
            Some(Ok(status)) => self.finish(status.code().unwrap_or(-1), ""),
        }
    }

    fn snapshot(&self, wait: Duration, cancel: bool) -> Value {
        let mut s = lock(&self.status);
        if cancel && !s.exited && s.done.is_none() && s.flag.is_empty() {
            s.flag = "cancel";
            close_tree(&self.tree);
        }
        if !wait.is_zero() && s.done.is_none() {
            s = self
                .changed
                .wait_timeout_while(s, wait, |v| v.done.is_none())
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let code = s
            .done
            .map(|(_, code)| if s.flag.is_empty() { code } else { -1 });
        let end = s.done.map_or_else(Instant::now, |(time, _)| time);
        let stderr = if s.err.0.is_empty() {
            s.flag.to_owned()
        } else {
            s.err.text()
        };
        json!({"mode":"isolated","shell":self.shell,"pid":self.pid,"running":s.done.is_none(),
               "exit_code":code,"stdout":s.out.text(),"stderr":stderr,"truncated":s.out.cut()||s.err.cut(),
               "timed_out":s.flag=="timeout","cancelled":s.flag=="cancel",
               "elapsed_ms":ms(end.saturating_duration_since(self.started))})
    }
    fn done(&self) -> Option<Instant> {
        lock(&self.status).done.map(|(at, _)| at)
    }
}

fn start(shell: &'static str, data: Vec<u8>, limit: Duration) -> Reply {
    let mut jobs = lock(&JOBS);
    if jobs
        .iter()
        .filter(|(_, task)| task.done().is_none())
        .count()
        >= 2
    {
        return Err("Two long jobs already running".into());
    }
    if jobs.len() >= 32 {
        let index = jobs
            .iter()
            .position(|(_, task)| task.done().is_some())
            .ok_or("Job table full")?;
        jobs.remove(index);
    }
    let (task, proc) = Task::spawn(shell)?;
    let key = Uuid::new_v4().simple().to_string();
    let mut status = task.snapshot(Duration::ZERO, false);
    status["job_id"] = json!(key);
    let worker = task.clone();
    thread::Builder::new()
        .name("isolated-job".into())
        .spawn(move || worker.drive(proc, &data, worker.started + limit))
        .map_err(|e| e.to_string())?;
    jobs.push_back((key, task));
    Ok(status)
}

fn arg_num(args: &Value, name: &str, default: u64, lo: u64, hi: u64) -> Result<u64, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| (lo..=hi).contains(n))
            .ok_or_else(|| format!("{name} outside {lo}..{hi}")),
    }
}

fn job(args: &Value) -> Reply {
    let key = args["job_id"].as_str().ok_or("Missing job_id")?;
    let cancel = match args.get("action").map(Value::as_str) {
        None | Some(Some("status")) => false,
        Some(Some("cancel")) => true,
        _ => return Err("Expected status or cancel".into()),
    };
    let wait = arg_num(args, "wait_ms", 0, 0, 20000)?;
    let task = lock(&JOBS)
        .iter()
        .find(|(id, _)| id == key)
        .map(|(_, task)| task.clone())
        .ok_or("Unknown/expired job or invalid wait_ms")?;
    let mut status = task.snapshot(
        Duration::from_millis(if cancel { 4000 } else { wait }),
        cancel,
    );
    status["job_id"] = json!(key);
    Ok(status)
}

fn request(tool: &str, args: &Value, begin: Instant) -> Reply {
    if STOPPING.load(Ordering::Acquire) {
        return Err("Connection closing".into());
    }
    if tool == "job" {
        return job(args);
    }
    if !matches!(tool, "run_short" | "start_long") {
        return Err("Unknown shell tool".into());
    }
    let command = args["command"].as_str().ok_or("Missing command")?;
    if command.trim().is_empty() || command.chars().count() > 16000 || command.contains('\0') {
        return Err("Expected 1..16000 characters of shell command".into());
    }
    let cwd = args["cwd"].as_str().ok_or("Missing cwd")?;
    if cwd.contains('\0')
        || !cwd.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || cwd.as_bytes().get(1) != Some(&b':')
        || !Path::new(cwd).is_absolute()
        || !Path::new(cwd).is_dir()
    {
        return Err("cwd must be an existing absolute local Windows directory".into());
    }
    let requested = args
        .get("shell")
        .map_or(Some("auto"), Value::as_str)
        .ok_or("Invalid shell")?;
    let shell = routing::select(command, requested)?;
    if tool == "start_long" || (args["timeout_ms"].is_null() && routing::long_task(command)) {
        let limit = if tool == "start_long" {
            arg_num(args, "timeout_s", 600, 1, 3600)?
        } else {
            600
        };
        return start(
            shell,
            routing::payload(cwd, command, shell),
            Duration::from_secs(limit),
        );
    }
    let limit = Duration::from_millis(arg_num(args, "timeout_ms", 5000, 100, 10000)?);
    let until = begin + Duration::from_secs(22);
    let pipeline = if shell == "bash" {
        routing::pipeline(command)
    } else {
        None
    };
    if shell == "powershell" || pipeline.is_some() {
        let pool = if shell == "bash" {
            BASH.get_or_init(Pool::new)
        } else {
            PS.get_or_init(Pool::new)
        };
        let data = routing::payload(cwd, pipeline.as_deref().unwrap_or(command), shell);
        let result = pool.exchange(shell, &data, limit, until)?;
        // "route" is emitted by the fixed PowerShell AST check before execution.
        if result["route"] != "isolated" {
            return Ok(result);
        }
    }
    let _lease = ISOLATED.acquire(until, Duration::ZERO)?;
    if Instant::now() >= until {
        return Err("Queue deadline exceeded; not retried".into());
    }
    let (task, proc) = Task::spawn(shell)?;
    task.drive(
        proc,
        &routing::payload(cwd, command, shell),
        until.min(task.started + limit),
    );
    Ok(task.snapshot(Duration::ZERO, false))
}

pub fn dispatch(tool: &str, args: &Value) -> Reply {
    let begin = Instant::now();
    let mut reply = request(tool, args, begin).unwrap_or_else(|e| {
        let mut r = failure(&e);
        if e.contains("deadline") {
            r["timed_out"] = json!(true);
        }
        r
    });
    if tool == "run_short" && reply.get("job_id").is_none() {
        reply["elapsed_ms"] = json!(ms(begin.elapsed()));
    }
    Ok(reply)
}

// One speculative PowerShell per Windows logon session. A named object is
// only a hint to skip work. No process shares a shell, pipes, or job handles.
// On failure, including a name collision, normal demand startup still works.
fn preheat_ticket(name: &str) -> Option<OwnedHandle> {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the nul-terminated name lives through CreateMutexW. The handle
    // is non-inheritable and never locked; the last close removes the object.
    unsafe {
        SetLastError(0);
        let raw = CreateMutexW(null(), 0, name.as_ptr());
        if raw.is_null() {
            return None;
        }
        let existing = GetLastError() == ERROR_ALREADY_EXISTS;
        let ticket = OwnedHandle::from_raw_handle(raw);
        (!existing).then_some(ticket)
    }
}

/// Start once. Short tool-discovery connections need no child processes.
pub fn warm() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    thread::spawn(|| {
        thread::sleep(Duration::from_millis(150));
        if STOPPING.load(Ordering::Acquire) {
            return;
        }
        let ticket = preheat_ticket(r"Local\PwshPool.Preheat.v1");
        if ticket.is_some() {
            let pool = PS.get_or_init(Pool::new);
            if let Some(lease) = pool.gate.preheat() {
                let data =
                    routing::payload(&assets().to_string_lossy(), "Write-Output 1", "powershell");
                let _ = pool.use_slot(
                    lease,
                    "powershell",
                    &data,
                    Duration::from_secs(5),
                    Instant::now() + Duration::from_secs(15),
                );
            }
        }
        while !STOPPING.load(Ordering::Acquire) {
            thread::sleep(Duration::from_secs(15));
            for pool in [PS.get(), BASH.get()].into_iter().flatten() {
                pool.retire(false);
            }
            lock(&JOBS).retain(|(_, task)| task.done().is_none_or(|end| end.elapsed() <= TTL));
        }
        drop(ticket);
    });
}

/// On EOF, also kill the trees of calls still running in dispatch threads.
pub fn shutdown() {
    STOPPING.store(true, Ordering::Release);
    for weak in lock(&CHILDREN).drain(..) {
        if let Some(tree) = weak.upgrade() {
            close_tree(&tree);
        }
    }
    for pool in [PS.get(), BASH.get()].into_iter().flatten() {
        pool.retire(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_slot_precedes_cold_slot_even_after_primary_retires() {
        let mut slots = Slots {
            hot: [false, true],
            ..Slots::default()
        };
        assert_eq!(slots.next(true), Some(1));
        slots.busy[1] = true;
        assert_eq!(slots.next(false), None);
        assert_eq!(slots.next(true), Some(0));
        slots.hot[1] = false;
        assert_eq!(slots.next(false), Some(0));
    }

    #[test]
    fn preheat_reserves_once_and_cannot_delay_expired_requests() {
        let gate = Gate::new();
        let mut preheat = gate.preheat().unwrap();
        assert!(gate.preheat().is_none());
        assert_eq!(lock(&gate.slots).next(true), None);
        assert!(gate.acquire(Instant::now(), Duration::ZERO).is_err());
        preheat.hot = true;
        drop(preheat);
        assert!(gate.preheat().is_none());
        let until = Instant::now() + Duration::from_secs(2);
        let first = gate.acquire(until, Duration::ZERO).unwrap();
        let second = gate.acquire(until, Duration::ZERO).unwrap();
        assert_ne!(first.index, second.index);
        assert!(gate.acquire(Instant::now(), Duration::ZERO).is_err());
        drop((first, second));
        assert!(gate.preheat().is_some());
    }

    #[test]
    fn concurrent_waiter_reuses_released_worker() {
        let gate = Gate::new();
        let mut preheat = gate.preheat().unwrap();
        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let gate = &gate;
            let task = scope.spawn(move || {
                tx.send(()).unwrap();
                let until = Instant::now() + Duration::from_secs(2);
                gate.acquire(until, Duration::ZERO).unwrap().index
            });
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            preheat.hot = true;
            drop(preheat);
            assert_eq!(task.join().unwrap(), 0);
        });
    }

    #[test]
    fn speculative_ticket_is_exclusive_and_released_by_close() {
        let name = format!(r"Local\PwshPool.Test.{}", Uuid::new_v4());
        let first = preheat_ticket(&name).unwrap();
        assert!(preheat_ticket(&name).is_none());
        drop(first);
        assert!(preheat_ticket(&name).is_some());
    }

    #[test]
    fn binary_and_split_frames() {
        let data = b"\0abc:\x00\x00word\n\0abcd:19\nnext";
        let mut r = BufReader::with_capacity(2, &data[..]);
        let (out, code) = frame(&mut r, b"\0abcd:").unwrap();
        assert_eq!(out.0, b"\0abc:\x00\x00word\n");
        assert_eq!(code, b"19");
        assert_eq!(r.fill_buf().unwrap()[0], b'n');
    }

    #[test]
    fn bounded_capture_preserves_framing() {
        let mut large = vec![b'x'; CAP + 88];
        large.extend_from_slice(b"\0abc:0\n\0abc:1\n");
        let mut r = BufReader::new(&large[..]);
        let (out, status) = frame(&mut r, b"\0abc:").unwrap();
        assert!(out.cut() && out.text().len() == CAP);
        assert_eq!(status, b"0");
        assert_eq!(frame(&mut r, b"\0abc:").unwrap().1, b"1");
    }

    #[test]
    fn environment_filter() {
        assert!(excluded("GITHUB_TOKEN", false));
        assert!(excluded("Secret", true));
        assert!(excluded("DATABASE_URL", false));
        assert!(excluded("db_dsn", true));
        assert!(excluded("CONNECTION_STRING", false));
        assert!(excluded("BASH_FUNC_echo%%", true));
        assert!(!excluded("PATH", true));
    }
}
