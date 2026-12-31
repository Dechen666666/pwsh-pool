//! Bounded, per-connection job table. Admission is FIFO within each resource
//! class, so a busy heavy lane cannot block an available light permit.
use super::*;
use crate::{capacity, logbook::Log, quick_git};
const MAX_JOBS: usize = 64;
const MEMORY_WAIT: Duration = Duration::from_secs(120);
static JOBS: Mutex<VecDeque<(String, Arc<Task>)>> = Mutex::new(VecDeque::new());
static CHANGED: Condvar = Condvar::new();

#[derive(Default)]
struct Status {
    out: Log,
    err: Log,
    upstream_cut: bool,
    active: Option<Tree>,
    pid: Option<u32>,
    mode: &'static str,
    admitted: Option<Instant>,
    promoted: bool,
    saved: Option<bool>,
    interactive: bool,
    exited: bool,
    done: Option<(Instant, i32)>,
    flag: &'static str,
    queue_reason: &'static str,
    memory: Option<capacity::Memory>,
    reserved_slots: usize,
}
pub(super) struct Task {
    id: String,
    durable: bool,
    completion: Option<crate::bell::Bell>,
    memory_mb: Option<u64>,
    started: Instant,
    shell: &'static str,
    heavy: bool,
    resource: Option<String>,
    status: Mutex<Status>,
    changed: Condvar,
}

impl Task {
    pub(super) fn bind(&self, proc: &Process, mode: &'static str) -> Result<(), String> {
        let mut s = lock(&self.status);
        if s.flag == "cancel" || STOPPING.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        s.pid = Some(proc.child.id());
        s.mode = mode;
        s.active = Some(proc.tree.clone());
        Ok(())
    }
    pub(super) fn unbind(&self, finished: bool) {
        let mut s = lock(&self.status);
        s.active = None;
        s.exited = finished;
    }
    pub(super) fn record(&self, out: Log, err: Log) {
        let mut s = lock(&self.status);
        s.out = out;
        s.err = err;
    }
    fn admit(&self) -> Result<capacity::Permit, String> {
        let mut jobs = lock(&JOBS);
        let mut blocked_since = None;
        loop {
            if STOPPING.load(Ordering::Acquire) || lock(&self.status).flag == "cancel" {
                return Err("Cancelled".into());
            }
            let interactive = lock(&self.status).interactive;
            let mut ahead = false;
            let mut active = 0;
            let mut before = true;
            for (_, t) in jobs.iter() {
                if std::ptr::eq(self, t.as_ref()) {
                    before = false;
                    continue;
                }
                let s = lock(&t.status);
                if s.done.is_some() || s.interactive != interactive {
                    continue;
                }
                if s.admitted.is_some() {
                    active += 1
                } else if before
                    && t.heavy == self.heavy
                    && t.resource == self.resource
                    && !self.can_bypass(t, &s)
                {
                    ahead = true
                }
            }
            let mut reason = if ahead {
                "fifo"
            } else if active >= crate::installation::get().local {
                "local_limit"
            } else {
                "global_slot_or_workspace"
            };
            if !ahead && active < crate::installation::get().local {
                let memory = self.memory_mb.map(capacity::Memory::sample).transpose()?;
                let slots = match memory {
                    Some(m) => m.slots(crate::installation::get().heavy),
                    None => Some(1),
                };
                lock(&self.status).memory = memory;
                if let Some(n) = slots {
                    if let Some(p) =
                        capacity::try_acquire(self.heavy, interactive, self.resource.as_deref(), n)?
                    {
                        let mut s = lock(&self.status);
                        if s.flag == "cancel" || STOPPING.load(Ordering::Acquire) {
                            return Err("Cancelled".into());
                        }
                        s.admitted = Some(Instant::now());
                        s.reserved_slots = n;
                        return Ok(p);
                    }
                } else {
                    reason = "memory_pressure";
                }
            }
            lock(&self.status).queue_reason = reason;
            if reason == "memory_pressure" {
                if blocked_since.get_or_insert_with(Instant::now).elapsed() >= MEMORY_WAIT {
                    return Err("Memory pressure persisted for 120s; command was not started. Review memory and requested_mb before retrying.".into());
                }
            } else {
                blocked_since = None;
            }
            jobs = CHANGED
                .wait_timeout(jobs, Duration::from_millis(75))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    // A command that cannot fit in memory must not deadlock a smaller
    // command in the same lane. Keep FIFO when requests are equal.
    fn can_bypass(&self, other: &Task, status: &Status) -> bool {
        status.queue_reason == "memory_pressure" && self.memory_mb < other.memory_mb
    }
    fn position(&self) -> usize {
        let jobs = lock(&JOBS);
        let interactive = lock(&self.status).interactive;
        let mut pos = 1;
        for (_, t) in jobs.iter() {
            if std::ptr::eq(self, t.as_ref()) {
                break;
            }
            let s = lock(&t.status);
            if t.heavy == self.heavy
                && t.resource == self.resource
                && s.interactive == interactive
                && s.admitted.is_none()
                && s.done.is_none()
                && !self.can_bypass(t, &s)
            {
                pos += 1;
            }
        }
        pos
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
        crate::flow::completed(&self.id);
        let mut s = lock(&self.status);
        if s.flag.is_empty() {
            s.flag = flag;
        }
        if self.durable || s.promoted {
            let actual = if s.flag.is_empty() { code } else { -1 };
            s.saved = Some(crate::receipts::save_job(
                &self.id,
                actual,
                s.flag,
                s.upstream_cut || s.out.cut() || s.err.cut(),
            ));
        }
        s.done = Some((Instant::now(), code));
        s.active = None;
        self.changed.notify_all();
        drop(s);
        if let Some(bell) = &self.completion {
            bell.ring();
        }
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
            let result = timed(&proc.tree.clone(), deadline, || {
                if !data.is_empty() {
                    proc.send(data)?;
                }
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

    fn execute(
        &self,
        cwd: &str,
        command: &str,
        limit: Duration,
        short: bool,
    ) -> Result<(), String> {
        let mut permit = self.admit()?;
        let deadline = Instant::now() + limit;
        if !lock(&self.status).interactive {
            return self.run(cwd, command, limit, short, deadline);
        }
        // The admission thread owns the Windows mutex. A running command
        // cannot be paused or replayed to switch quotas.
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                struct Completion<'a>(&'a Task);
                impl Drop for Completion<'_> {
                    fn drop(&mut self) {
                        let mut s = lock(&self.0.status);
                        s.exited = true;
                        self.0.changed.notify_all();
                    }
                }
                let _guard = Completion(self);
                self.run(cwd, command, limit, short, deadline)
            });
            let s = self
                .changed
                .wait_while(lock(&self.status), |s| {
                    !s.promoted && !s.exited && s.done.is_none()
                })
                .unwrap_or_else(|e| e.into_inner());
            let transfer = s.promoted && !s.exited && s.done.is_none();
            drop(s);
            if transfer {
                let mut jobs = lock(&JOBS);
                loop {
                    let busy = jobs
                        .iter()
                        .filter(|(_, t)| {
                            let s = lock(&t.status);
                            !s.interactive && s.admitted.is_some() && s.done.is_none()
                        })
                        .count();
                    let mut s = lock(&self.status);
                    if s.done.is_some() || s.exited {
                        break;
                    }
                    if busy < crate::installation::get().local && permit.promote() {
                        s.interactive = false;
                        CHANGED.notify_all();
                        break;
                    }
                    drop(s);
                    jobs = CHANGED
                        .wait_timeout(jobs, Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
            handle
                .join()
                .map_err(|_| "Foreground worker stopped".to_string())?
        })
    }
    fn run(
        &self,
        cwd: &str,
        command: &str,
        limit: Duration,
        short: bool,
        deadline: Instant,
    ) -> Result<(), String> {
        if short {
            if let Some(cmd) = quick_git::command(cwd, command) {
                let mut s = lock(&self.status);
                if s.flag == "cancel" {
                    return Err("Cancelled".into());
                }
                let proc = Process::direct(cmd, false, false)?;
                s.active = Some(proc.tree.clone());
                s.pid = Some(proc.child.id());
                s.mode = "direct";
                drop(s);
                self.drive(proc, &[], deadline);
                return Ok(());
            }
            let pipeline = if self.shell == "bash" {
                routing::pipeline(command)
            } else {
                None
            };
            if self.shell == "powershell" || pipeline.is_some() {
                let pool = if self.shell == "bash" {
                    BASH.get_or_init(Pool::new)
                } else {
                    PS.get_or_init(Pool::new)
                };
                let data =
                    routing::payload(cwd, pipeline.as_deref().unwrap_or(command), self.shell);
                let v = pool.exchange(self.shell, &data, limit, deadline, self)?;
                // Only a pre-execution AST rejection can fall through.
                if v["route"] != "isolated" {
                    let mut s = lock(&self.status);
                    if s.out.is_empty() {
                        s.out.push(v["stdout"].as_str().unwrap_or("").as_bytes());
                    }
                    if s.err.is_empty() {
                        s.err.push(v["stderr"].as_str().unwrap_or("").as_bytes());
                    }
                    s.upstream_cut = v["truncated"] == true;
                    s.exited = true;
                    drop(s);
                    self.finish(
                        v["exit_code"].as_i64().unwrap_or(-1) as i32,
                        if v["timed_out"] == true {
                            "timeout"
                        } else {
                            ""
                        },
                    );
                    return Ok(());
                }
            }
        }
        if Instant::now() >= deadline {
            self.finish(-1, "timeout");
            return Ok(());
        }
        let proc = if self.shell == "powershell" {
            take_spare()?
        } else {
            Process::spawn(self.shell, false)?
        };
        self.bind(&proc, "isolated")?;
        self.drive(proc, &routing::payload(cwd, command, self.shell), deadline);
        Ok(())
    }
    fn snapshot(&self, wait: Duration, cancel: bool, promote: bool) -> Value {
        let mut s = lock(&self.status);
        if cancel && !s.exited && s.done.is_none() && s.flag.is_empty() {
            s.flag = "cancel";
            if let Some(tree) = &s.active {
                close_tree(tree);
            }
            CHANGED.notify_all();
        }
        if !wait.is_zero() && s.done.is_none() {
            s = self
                .changed
                .wait_timeout_while(s, wait, |v| v.done.is_none())
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if promote && s.done.is_none() {
            s.promoted = true;
            if s.admitted.is_none() {
                s.interactive = false;
            }
            self.changed.notify_all();
            CHANGED.notify_all();
        }
        let code = s
            .done
            .map(|(_, code)| if s.flag.is_empty() { code } else { -1 });
        let end = s.done.map_or_else(Instant::now, |(time, _)| time);
        let queued = s.done.is_none() && s.admitted.is_none();
        let stderr = if s.err.is_empty() {
            s.flag.to_owned()
        } else {
            s.err.text()
        };
        let mut result = json!({"mode":s.mode,"shell":self.shell,"pid":s.pid,"running":s.done.is_none(),
            "exit_code":code,"stdout":s.out.text(),"stderr":stderr,"truncated":s.upstream_cut||s.out.cut()||s.err.cut(),
            "upstream_truncated":s.upstream_cut,"timed_out":s.flag=="timeout","cancelled":s.flag=="cancel",
            "interactive":s.interactive,"queued":queued,"promoted":s.promoted,"class":if self.heavy{"heavy"}else{"light"},
            "queue_ms":ms(s.admitted.unwrap_or(end).saturating_duration_since(self.started)),
            "elapsed_ms":ms(end.saturating_duration_since(self.started))});
        if let Some(m) = s.memory {
            result["memory"] = m.report();
        }
        if self.heavy && s.reserved_slots > 0 {
            result["reserved_slots"] = json!(s.reserved_slots);
        }
        if queued {
            result["queue_reason"] = json!(if s.queue_reason.is_empty() {
                "admission_pending"
            } else {
                s.queue_reason
            });
        }
        if let Some(saved) = s.saved {
            result["receipt_saved"] = json!(saved);
        }
        drop(s);
        if queued {
            result["queue_position"] = json!(self.position());
        }
        result
    }
    fn done(&self) -> Option<Instant> {
        lock(&self.status).done.map(|(at, _)| at)
    }
}

pub(super) fn submit(
    shell: &'static str,
    cwd: &str,
    command: &str,
    limit: Duration,
    foreground: Option<Duration>,
    args: &Value,
) -> Reply {
    let key = Uuid::new_v4().simple().to_string();
    let mut work = capacity::classify(command);
    let requested = args
        .get("memory_mb")
        .map(|_| arg_num(args, "memory_mb", 0, 1, 65536))
        .transpose()?;
    work.heavy |= args["heavy"] == true || requested.is_some();
    let task = Arc::new(Task {
        id: key.clone(),
        completion: crate::bell::Bell::new(&key, true),
        memory_mb: work
            .heavy
            .then(|| requested.unwrap_or(if work.cad { 1536 } else { 256 })),
        durable: foreground.is_none(),
        started: Instant::now(),
        shell,
        heavy: work.heavy,
        resource: work.godot.then(|| capacity::resource(cwd)),
        status: Mutex::new(Status {
            mode: "isolated",
            interactive: foreground.is_some() && !work.heavy,
            ..Default::default()
        }),
        changed: Condvar::new(),
    });
    let mut jobs = lock(&JOBS);
    let retire = if jobs.len() >= MAX_JOBS {
        Some(
            jobs.iter()
                .position(|(_, t)| t.done().is_some())
                .ok_or("Job table full")?,
        )
    } else {
        None
    };
    let worker = task.clone();
    let (cwd, cmd) = (cwd.to_owned(), command.to_owned());
    thread::Builder::new()
        .name("job".into())
        .spawn(move || {
            struct Wake;
            impl Drop for Wake {
                fn drop(&mut self) {
                    let _guard = lock(&JOBS);
                    CHANGED.notify_all();
                }
            }
            let _wake = Wake;
            let error = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker.execute(&cwd, &cmd, limit, foreground.is_some())
            })) {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e,
                Err(_) => "Job worker failed; inspect effects before retrying".to_string(),
            };
            lock(&worker.status).err.push(error.as_bytes());
            worker.finish(-1, "failed");
        })
        .map_err(|e| e.to_string())?;
    if let Some(n) = retire {
        jobs.remove(n);
    }
    jobs.push_back((key.clone(), task.clone()));
    drop(jobs);
    let mut result = task.snapshot(
        foreground.unwrap_or(Duration::ZERO),
        false,
        foreground.is_some(),
    );
    if foreground.is_none() || result["running"] == true || result["truncated"] == true {
        result["job_id"] = json!(key);
    } else {
        lock(&JOBS).retain(|(id, _)| *id != key);
    }
    Ok(result)
}
// The worker's Wake guard holds JOBS before signalling CHANGED. Checking
// completion under the same mutex avoids losing a finish between check and wait.
pub(crate) fn wait_any(ids: &[&str], limit: Duration, cancelled: &AtomicBool) {
    let table = lock(&JOBS);
    let _guard = CHANGED
        .wait_timeout_while(table, limit, |rows| {
            !cancelled.load(Ordering::Acquire)
                && ids.iter().all(|id| {
                    rows.iter()
                        .find(|(key, _)| key == id)
                        .is_some_and(|(_, task)| task.done().is_none())
                })
        })
        .unwrap_or_else(|e| e.into_inner());
}

pub(crate) fn wake_waiters() {
    let _guard = lock(&JOBS);
    CHANGED.notify_all();
}

pub(super) fn job(args: &Value) -> Reply {
    let key = args["job_id"].as_str().ok_or("Missing job_id")?;
    let cancel = match args.get("action").map(Value::as_str) {
        None | Some(Some("status" | "log")) => false,
        Some(Some("cancel")) => true,
        _ => return Err("Expected status, log or cancel".into()),
    };
    let wait = arg_num(args, "wait_ms", 0, 0, 120000)?;
    let cap = arg_num(args, "max_chars", 32768, 8, 1048576)?.min(32768);
    let task = lock(&JOBS)
        .iter()
        .find(|(id, _)| id == key)
        .map(|(_, task)| task.clone());
    let Some(task) = task else {
        if !cancel && args["action"] != "log" {
            if let Some(r) = crate::receipts::recover(key) {
                return Ok(r);
            }
        }
        return Err("Unknown/expired job. Check original effects before retrying.".into());
    };
    if args["action"] == "log" {
        let s = lock(&task.status);
        let log = match args
            .get("stream")
            .and_then(Value::as_str)
            .unwrap_or("stdout")
        {
            "stdout" => &s.out,
            "stderr" => &s.err,
            _ => return Err("Invalid stream".into()),
        };
        let mut page_args = args.clone();
        if args.get("max_chars").is_some() {
            let length = arg_num(args, "length", cap, 1, 65536)?;
            page_args["length"] = json!(length.min(cap));
        }
        let mut page = log.page(&page_args)?;
        page["action"] = json!("log");
        page["job_id"] = json!(key);
        page["running"] = json!(s.done.is_none());
        page["upstream_truncated"] = json!(s.upstream_cut);
        if s.upstream_cut {
            page["truncated"] = json!(true);
        }
        return Ok(page);
    }
    let mut status = task.snapshot(
        Duration::from_millis(if cancel { 4000 } else { wait }),
        cancel,
        false,
    );
    status["job_id"] = json!(key);
    if args.get("cursor").is_some() {
        let s = lock(&task.status);
        for (name, log) in [("stdout", &s.out), ("stderr", &s.err)] {
            let offset = args["cursor"]
                .get(name)
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let page = log.page(&json!({"offset":offset,"length":cap/2}))?;
            status[name] = page["text"].clone();
            status["cursor"][name] = page["next_offset"].clone();
            status["has_more"][name] = page["has_more"].clone();
            status["truncated"] = json!(status["truncated"] == true || page["truncated"] == true);
        }
    }
    if args.get("cursor").is_none() && cap < 32768 {
        for name in ["stdout", "stderr"] {
            if let Some(text) = status[name].as_str() {
                if let Some((cut, _)) = text.char_indices().nth((cap / 2) as usize) {
                    status[name] = json!(&text[..cut]);
                    status["truncated"] = json!(true);
                    status["read_hint"] =
                        json!("Read remaining output with action=log and stream.");
                }
            }
        }
    }
    Ok(status)
}

pub(super) fn expire() {
    lock(&JOBS).retain(|(_, task)| task.done().is_none_or(|end| end.elapsed() <= TTL));
}
