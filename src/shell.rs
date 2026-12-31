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

#[cfg(test)]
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
#[path = "jobs.rs"]
mod jobs;
use jobs::{job, Task};
pub(crate) use jobs::{wait_any, wake_waiters};
// A spare is an untouched, single-use isolated process. Only ticket names
// cross connection boundaries; the private pipes and Job Object never do.
const SPARE_LIMIT: usize = 4;
const SPARE_TTL: Duration = Duration::from_secs(90);
const SPARE_PREFIX: &str = r"Global\PwshPool.Spare.v2";

struct Spare<T> {
    ready: Option<(T, Instant)>,
    filling: bool,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Self {
            ready: None,
            filling: false,
        }
    }

    fn reserve(&mut self) -> bool {
        if self.filling || self.ready.is_some() {
            return false;
        }
        self.filling = true;
        true
    }

    fn retire(&mut self, now: Instant, dead: impl FnOnce(&mut T) -> bool) -> Option<(T, Instant)> {
        let (item, since) = self.ready.as_mut()?;
        if now.saturating_duration_since(*since) >= SPARE_TTL || dead(item) {
            self.ready.take()
        } else {
            None
        }
    }
}

static SPARE: Mutex<Spare<Process>> = Mutex::new(Spare::new());

fn spare_ticket(prefix: &str) -> Option<OwnedHandle> {
    (0..SPARE_LIMIT).find_map(|slot| preheat_ticket(&format!("{prefix}.{slot}")))
}

fn refill() {
    if STOPPING.load(Ordering::Acquire) || !lock(&SPARE).reserve() {
        return;
    }
    if thread::Builder::new()
        .spawn(|| {
            let ready = spare_ticket(SPARE_PREFIX).and_then(|ticket| {
                let mut proc = Process::spawn("powershell", false).ok()?;
                proc.ticket = Some(ticket);
                Some((proc, Instant::now()))
            });
            let mut spare = lock(&SPARE);
            spare.filling = false;
            if !STOPPING.load(Ordering::Acquire) {
                spare.ready = ready;
            }
        })
        .is_err()
    {
        lock(&SPARE).filling = false;
    }
}

fn take_spare() -> Result<Process, String> {
    let spare = lock(&SPARE).ready.take();
    if let Some((mut p, _)) = spare {
        p.ticket.take();
        if matches!(p.child.try_wait(), Ok(None)) {
            refill();
            return Ok(p);
        }
    }
    refill();
    Process::spawn("powershell", false)
}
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
    ticket: Option<OwnedHandle>,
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
        cmd.current_dir(root);
        Self::direct(cmd, pooled, bash)
    }
    fn direct(mut cmd: Command, pooled: bool, bash: bool) -> Result<Self, String> {
        for (key, _) in env::vars_os() {
            if excluded(&key.to_string_lossy(), bash) {
                cmd.env_remove(key);
            }
        }
        let mut child = cmd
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
        let proc = Self {
            child,
            tree,
            ticket: None,
        };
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

type Capture = crate::logbook::Log;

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

    fn request(&mut self, data: &[u8], task: Option<&Task>) -> io::Result<Value> {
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
            if let Some(t) = task {
                t.record(stdout, stderr);
            }
            Ok(json!({"exit_code":status}))
        } else {
            self.proc.send(data)?;
            let row = line(&mut self.out, 100 * 1024 * 1024)?;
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

    fn exchange(
        &self,
        shell: &str,
        data: &[u8],
        limit: Duration,
        until: Instant,
        task: &Task,
    ) -> Reply {
        let grace = Duration::from_millis(if shell == "bash" { 12 } else { 25 });
        let lease = self.gate.acquire(until, grace)?;
        self.use_slot(lease, shell, data, limit, until, Some(task))
    }

    fn use_slot(
        &self,
        mut lease: Lease<'_>,
        shell: &str,
        data: &[u8],
        limit: Duration,
        until: Instant,
        task: Option<&Task>,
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
        if let Some(t) = task {
            t.bind(&worker.proc, "pool")?;
        }
        let response = timed(&tree, deadline, || worker.request(data, task));
        if let Some(t) = task {
            t.unbind(!matches!(&response,Some(Ok(v)) if v["route"]=="isolated"));
        }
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

fn arg_num(args: &Value, name: &str, default: u64, lo: u64, hi: u64) -> Result<u64, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| (lo..=hi).contains(n))
            .ok_or_else(|| format!("{name} outside {lo}..{hi}")),
    }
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
    let long =
        tool == "start_long" || (args["timeout_ms"].is_null() && routing::long_task(command));
    let hard = arg_num(
        args,
        if tool == "start_long" {
            "timeout_s"
        } else {
            "background_timeout_s"
        },
        600,
        1,
        3600,
    )?;
    let wait = if long {
        None
    } else {
        Some(
            Duration::from_millis(arg_num(args, "timeout_ms", 5000, 100, 10000)?)
                .saturating_sub(begin.elapsed()),
        )
    };
    jobs::submit(shell, cwd, command, Duration::from_secs(hard), wait, args)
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

// A named object is only a hint to skip speculative work.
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
        // Pool startup stays session-wide. The isolated spare has its own
        // machine-wide budget and can warm on every active connection.
        refill();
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
                    None,
                );
            }
        }
        while !STOPPING.load(Ordering::Acquire) {
            thread::sleep(Duration::from_secs(15));
            for pool in [PS.get(), BASH.get()].into_iter().flatten() {
                pool.retire(false);
            }
            // Reap outside the lock. An idle connection only refills on demand.
            let retired =
                lock(&SPARE).retire(Instant::now(), |p| !matches!(p.child.try_wait(), Ok(None)));
            drop(retired);
            jobs::expire();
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
    lock(&SPARE).ready.take();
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
    fn spare_budget_caps_connections_and_recycles_slots() {
        let prefix = format!(r"Global\PwshPool.Test.{}", Uuid::new_v4());
        let mut tickets: Vec<_> = (0..SPARE_LIMIT)
            .map(|_| spare_ticket(&prefix).unwrap())
            .collect();
        assert!(spare_ticket(&prefix).is_none());
        drop(tickets.pop());
        let _replacement = spare_ticket(&prefix).unwrap();
        assert!(spare_ticket(&prefix).is_none());
    }

    #[test]
    fn spare_reservation_survives_concurrent_demand_and_retires_on_idle_or_exit() {
        let mut slot = Spare::new();
        assert!(slot.reserve());
        assert!(slot.ready.take().is_none());
        assert!(!slot.reserve());
        let now = Instant::now();
        slot.ready = Some((1, now));
        slot.filling = false;
        assert!(!slot.reserve());
        assert!(slot.retire(now, |_| false).is_none());
        assert_eq!(slot.retire(now + SPARE_TTL, |_| false), Some((1, now)));
        assert!(slot.reserve());
        slot.ready = Some((2, now));
        slot.filling = false;
        assert_eq!(slot.retire(now, |_| true), Some((2, now)));
        assert!(slot.reserve());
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
        assert_eq!(out.text().as_bytes(), b"\0abc:\x00\x00word\n");
        assert_eq!(code, b"19");
        assert_eq!(r.fill_buf().unwrap()[0], b'n');
    }

    #[test]
    fn bounded_capture_preserves_framing() {
        let mut large = vec![b'x'; CAP + 88];
        large.extend_from_slice(b"\0abc:0\n\0abc:1\n");
        let mut r = BufReader::new(&large[..]);
        let (out, status) = frame(&mut r, b"\0abc:").unwrap();
        assert!(out.cut() && out.text().len() <= CAP);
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
