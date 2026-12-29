//! Optional local broker. One native stdio process per session isolates all process
//! globals (job IDs, pending edit versions, metrics and leases). No disk spool.
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    mem::{size_of, size_of_val},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, ChildStdout, Command, Stdio},
    ptr::null_mut,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use uuid::{Uuid, Variant, Version};
use windows_sys::Win32::{
    Foundation::{
        LocalFree, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
        INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, TokenIntegrityLevel, TokenStatistics, TokenUser, SECURITY_ATTRIBUTES,
        SID_AND_ATTRIBUTES, TOKEN_QUERY, TOKEN_STATISTICS,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    },
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            GetNamedPipeServerProcessId, PIPE_REJECT_REMOTE_CLIENTS,
        },
        Threading::{
            GetCurrentThreadId, OpenProcess, OpenProcessToken, OpenThread,
            QueryFullProcessImageNameW, CREATE_NO_WINDOW, PROCESS_QUERY_LIMITED_INFORMATION,
            THREAD_TERMINATE,
        },
        IO::CancelSynchronousIo,
    },
};

const SESSION: &str = "PWSH_POOL_BROKER_SESSION";
const CAPACITY: usize = 12;
const LISTENERS: u32 = CAPACITY as u32 + 2;
const DETACHED_TTL: Duration = Duration::from_secs(3600 + 600);
const RESPONSE_LIMIT: u64 = 64 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(5);
const ROLES: [&str; 3] = ["", "codex", "claude"];
type Key = [u8; 32];

const HANDSHAKE: Duration = Duration::from_secs(5);
const TRANSFER: Duration = Duration::from_secs(15);
const WORKER_IO: Duration = Duration::from_secs(150);

// One sleeping watchdog per process. The locked registration ends before
// another operation starts on this thread; cancellation cannot hit idle reads.
struct Pending {
    id: u32,
    thread: OwnedHandle,
    until: Instant,
}
static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
static CHANGED: Condvar = Condvar::new();

fn watchdog() {
    let mut pending = PENDING.lock().unwrap();
    loop {
        let now = Instant::now();
        for call in pending.iter().filter(|call| call.until <= now) {
            // Cancellation can race the next ReadFile or WriteFile. Retry only
            // while this call is still registered, never resend a request.
            unsafe { CancelSynchronousIo(call.thread.as_raw_handle()) };
        }
        pending = match pending.iter().map(|call| call.until).min() {
            None => CHANGED.wait(pending).unwrap(),
            Some(until) => {
                let delay = until
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(25));
                CHANGED.wait_timeout(pending, delay).unwrap().0
            }
        };
    }
}

struct Deadline(u32);

impl Deadline {
    fn arm(budget: Duration) -> io::Result<Self> {
        static READY: OnceLock<io::Result<()>> = OnceLock::new();
        if READY
            .get_or_init(|| thread::Builder::new().spawn(watchdog).map(drop))
            .is_err()
        {
            return Err(io::Error::other("Cannot start broker I/O watchdog"));
        }
        // CancelSynchronousIo requires THREAD_TERMINATE on our own thread.
        let id = unsafe { GetCurrentThreadId() };
        let raw = unsafe { OpenThread(THREAD_TERMINATE, 0, id) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        PENDING.lock().unwrap().push(Pending {
            id,
            thread: unsafe { OwnedHandle::from_raw_handle(raw) },
            until: Instant::now() + budget,
        });
        CHANGED.notify_one();
        Ok(Self(id))
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        PENDING.lock().unwrap().retain(|call| call.id != self.0);
        CHANGED.notify_one();
    }
}

// Do not propagate unrelated variables (particularly the reconnect token) to
// commands. Different launch configurations must not inherit the first client's.
const ENVIRONMENT: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "WINDIR",
    "COMSPEC",
    "PATH",
    "PATHEXT",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "APPDATA",
    "TEMP",
    "TMP",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramData",
    "ProgramW6432",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "PSModulePath",
    "HOME",
    "PWSH_POOL_POLICY_FILE",
    "PWSH_POOL_PROJECT_ROOT",
    "PWSH_POOL_AUTO_GRAPH",
    "PWSH_POOL_GRAPH_CACHE",
    "PWSH_POOL_GRAPH_PATH",
    "PWSH_POOL_GRAPHIFY",
    "PWSH_POOL_SERENA",
    "PWSH_POOL_GODOT",
    "PWSH_POOL_PYTHON",
];

fn child_command() -> io::Result<Command> {
    let mut cmd = Command::new(env::current_exe()?);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .env_clear()
        .stderr(Stdio::null());
    for &name in ENVIRONMENT {
        if let Some(value) = env::var_os(name) {
            cmd.env(name, value);
        }
    }
    Ok(cmd)
}

fn session_key(value: &str, role: u8) -> io::Result<Key> {
    let id = Uuid::try_parse(value)
        .ok()
        .filter(|id| {
            id.get_variant() == Variant::RFC4122
                && id.get_version() == Some(Version::Random)
                && id.hyphenated().to_string().eq_ignore_ascii_case(value)
        })
        .ok_or_else(|| {
            io::Error::other("Set PWSH_POOL_BROKER_SESSION to a private random UUID v4")
        })?;
    let mut h = Sha256::new();
    h.update(b"pwsh-pool/v5/session");
    h.update([role]);
    h.update(id.as_bytes());
    Ok(h.finalize().into())
}

#[derive(PartialEq, Eq)]
struct Identity {
    user: String,
    integrity: String,
    logon: (i32, u32),
    image: Vec<u16>,
}

fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn identity(pid: u32) -> io::Result<Identity> {
    // TokenUser and TokenIntegrityLevel both start with SID_AND_ATTRIBUTES.
    // The SID points into the aligned scratch buffer, valid only until reuse.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = OwnedHandle::from_raw_handle(process);
        let mut image = vec![0u16; 32768];
        let mut len = image.len() as u32;
        check(QueryFullProcessImageNameW(
            process.as_raw_handle(),
            0,
            image.as_mut_ptr(),
            &mut len,
        ))?;
        image.truncate(len as usize);
        let mut token = null_mut();
        check(OpenProcessToken(
            process.as_raw_handle(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        let mut stats = TOKEN_STATISTICS::default();
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            (&mut stats as *mut TOKEN_STATISTICS).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut len,
        ))?;
        let sid = |class| -> io::Result<String> {
            let mut buf = [0u64; 64];
            let mut bytes = 0;
            check(GetTokenInformation(
                token.as_raw_handle(),
                class,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut bytes,
            ))?;
            let mut s = null_mut();
            check(ConvertSidToStringSidW(
                (*buf.as_ptr().cast::<SID_AND_ATTRIBUTES>()).Sid,
                &mut s,
            ))?;
            let mut n = 0;
            while *s.add(n) != 0 {
                n += 1;
            }
            let result = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s.cast());
            Ok(result)
        };
        Ok(Identity {
            user: sid(TokenUser)?,
            integrity: sid(TokenIntegrityLevel)?,
            logon: (
                stats.AuthenticationId.HighPart,
                stats.AuthenticationId.LowPart,
            ),
            image,
        })
    }
}

struct Endpoint {
    owner: Identity,
    path: String,
}

impl Endpoint {
    fn local() -> io::Result<Self> {
        let owner = identity(std::process::id())?;
        let mut h = Sha256::new();
        h.update(owner.user.as_bytes());
        h.update(owner.integrity.as_bytes());
        h.update(owner.logon.0.to_le_bytes());
        h.update(owner.logon.1.to_le_bytes());
        h.update(env::current_exe()?.as_os_str().as_encoded_bytes());
        h.update([0]);
        h.update(env::current_dir()?.as_os_str().as_encoded_bytes());
        for &key in ENVIRONMENT {
            h.update([0]);
            if let Some(v) = env::var_os(key) {
                h.update(v.as_encoded_bytes());
            }
        }
        Ok(Self {
            owner,
            path: format!(r"\\.\pipe\pwsh-pool-v5-mux-{:x}", h.finalize()),
        })
    }

    fn verify_peer(&self, pipe: HANDLE, is_server: bool) -> io::Result<()> {
        let mut pid = 0;
        unsafe {
            check(if is_server {
                GetNamedPipeClientProcessId(pipe, &mut pid)
            } else {
                GetNamedPipeServerProcessId(pipe, &mut pid)
            })?;
        }
        if identity(pid)? != self.owner {
            return Err(io::Error::other("Broker peer identity mismatch"));
        }
        Ok(())
    }

    fn listen(&self, first: bool) -> io::Result<File> {
        let name: Vec<_> = self.path.encode_utf16().chain([0]).collect();
        let acl: Vec<_> = format!("D:P(A;;GA;;;{})", self.owner.user)
            .encode_utf16()
            .chain([0])
            .collect();
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 0,
        };
        unsafe {
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.as_ptr(),
                SDDL_REVISION_1,
                &mut attrs.lpSecurityDescriptor,
                null_mut(),
            ))?;
            let flags = if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
            let raw = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | flags,
                PIPE_REJECT_REMOTE_CLIENTS,
                LISTENERS,
                65536,
                65536,
                1000,
                &attrs,
            );
            let result = if raw == INVALID_HANDLE_VALUE {
                Err(io::Error::last_os_error())
            } else {
                Ok(File::from_raw_handle(raw))
            };
            LocalFree(attrs.lpSecurityDescriptor);
            result
        }
    }

    fn connect(&self, start: bool) -> io::Result<Option<File>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut launched = false;
        loop {
            let result = OpenOptions::new()
                .read(true)
                .write(true)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(&self.path);
            match result {
                Ok(pipe) => {
                    self.verify_peer(pipe.as_raw_handle(), false)?;
                    return Ok(Some(pipe));
                }
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                    if !start {
                        return Ok(None);
                    }
                    if !launched {
                        // Windows may inherit the parent's other inheritable
                        // handles even with all three child streams redirected.
                        // A retained writer would keep the MCP client's pipe open.
                        use windows_sys::Win32::Foundation::{
                            SetHandleInformation, HANDLE_FLAG_INHERIT,
                        };
                        for handle in [
                            io::stdin().as_raw_handle(),
                            io::stdout().as_raw_handle(),
                            io::stderr().as_raw_handle(),
                        ] {
                            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                                // SAFETY: these handles belong to this stdio forwarder.
                                check(unsafe {
                                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0)
                                })?;
                            }
                        }
                        let _daemon = child_command()?
                            .arg("--broker-auto")
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .spawn()?;
                        launched = true;
                    }
                }
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
                Err(e) => return Err(e),
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
}

fn frame(input: &mut impl BufRead, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    if input.take(limit + 1).read_until(b'\n', &mut line)? == 0 {
        return Ok(None);
    }
    if !line.ends_with(b"\n") || line.len() as u64 > limit {
        return Err(io::Error::other("Incomplete or oversized broker frame"));
    }
    Ok(Some(line))
}

fn request_frame(input: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    // No timeout before the first byte: a healthy MCP client can sit idle.
    if input.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let _deadline = Deadline::arm(TRANSFER)?;
    frame(input, crate::LIMIT)
}

fn notification(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line)
        .is_ok_and(|v| v["jsonrpc"] == "2.0" && v["method"].is_string() && v.get("id").is_none())
}

struct Worker {
    child: Child,
    output: BufReader<ChildStdout>,
    detached: Instant,
}

impl Worker {
    fn start(role: &str) -> io::Result<Self> {
        let mut command = child_command()?;
        command.arg("--classic");
        command.current_dir(
            WORKSPACE
                .get()
                .ok_or_else(|| io::Error::other("Missing workspace"))?,
        );
        if !role.is_empty() {
            command.arg(role);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self {
            child,
            output,
            detached: Instant::now(),
        })
    }

    fn alive(&mut self) -> bool {
        self.detached.elapsed() < DETACHED_TTL && matches!(self.child.try_wait(), Ok(None))
    }

    fn acquire(mut prior: Option<Self>, role: &str) -> io::Result<(Self, u8)> {
        if let Some(w) = prior.take_if(Worker::alive) {
            return Ok((w, b'R'));
        }
        if let Some(expired) = prior {
            expired.retire()?;
        }
        Ok((Self::start(role)?, b'N'))
    }

    fn retire(mut self) -> io::Result<()> {
        // Close both directions: EOF initiates shutdown and a broken reader
        // also unblocks a worker stuck writing an oversized response.
        drop(self.child.stdin.take());
        drop(self.output);
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                self.child.kill()?;
                let stop = Instant::now() + Duration::from_secs(1);
                while self.child.try_wait()?.is_none() {
                    if Instant::now() >= stop {
                        return Err(io::Error::other("Worker termination unconfirmed"));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn forward(&mut self, pipe: &mut BufReader<&mut File>) -> bool {
        self.pump(pipe).is_ok()
    }

    fn pump(&mut self, pipe: &mut BufReader<&mut File>) -> io::Result<()> {
        let mut pending = PendingIds::default();
        let mut attached = true;
        loop {
            if !pending.0.is_empty() {
                pending.check_age(WORKER_IO)?;
                if available(&self.output, self.output.get_ref().as_raw_handle())? {
                    let _deadline = Deadline::arm(TRANSFER)?;
                    let reply = frame(&mut self.output, RESPONSE_LIMIT)?
                        .ok_or_else(|| io::Error::other("Worker disconnected"))?;
                    pending.remove(&reply)?;
                    if attached && pipe.get_mut().write_all(&reply).is_err() {
                        attached = false
                    }
                    continue;
                }
            }
            if !attached {
                if pending.0.is_empty() {
                    return Ok(());
                }
            } else if pending.0.len() < 32
                && (pending.0.is_empty()
                    || available(pipe, pipe.get_ref().as_raw_handle()).unwrap_or(true))
            {
                match request_frame(pipe) {
                    Ok(Some(request)) => {
                        if !notification(&request) {
                            pending.add(&request)?;
                            let _deadline = Deadline::arm(TRANSFER)?;
                            self.child
                                .stdin
                                .as_mut()
                                .expect("piped stdin")
                                .write_all(&request)?;
                        }
                    }
                    _ => attached = false,
                }
                continue;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

// All requests go through the native concurrent dispatcher. Never reuse a
// worker until every outstanding response has been drained and matched.
#[derive(Default)]
struct PendingIds(HashMap<serde_json::Value, Instant>);
impl PendingIds {
    fn id(line: &[u8]) -> serde_json::Value {
        serde_json::from_slice::<serde_json::Value>(line)
            .ok()
            .and_then(|mut v| v.get_mut("id").map(serde_json::Value::take))
            .unwrap_or_default()
    }
    fn add(&mut self, line: &[u8]) -> io::Result<()> {
        if self.0.insert(Self::id(line), Instant::now()).is_some() {
            return Err(io::Error::other("Duplicate in-flight JSON-RPC ID"));
        }
        Ok(())
    }
    fn remove(&mut self, line: &[u8]) -> io::Result<()> {
        self.0
            .remove(&Self::id(line))
            .map(|_| ())
            .ok_or_else(|| io::Error::other("Unmatched broker reply"))
    }
    fn check_age(&self, limit: Duration) -> io::Result<()> {
        if self.0.values().any(|start| start.elapsed() > limit) {
            return Err(io::Error::other("Broker reply timed out"));
        }
        Ok(())
    }
}
fn available<T: Read>(reader: &BufReader<T>, raw: HANDLE) -> io::Result<bool> {
    if !reader.buffer().is_empty() {
        return Ok(true);
    }
    let mut bytes = 0;
    // SAFETY: raw is the live reader's pipe, and no data buffer is requested.
    check(unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            raw,
            null_mut(),
            0,
            null_mut(),
            &mut bytes,
            null_mut(),
        )
    })?;
    Ok(bytes > 0)
}

// An occupied key with no worker is leased by exactly one connection.
type Sessions = Mutex<HashMap<Key, Option<Worker>>>;

// Keep the key reserved during shutdown, without blocking other sessions.
fn release(sessions: &Sessions, key: Key, worker: Worker) -> io::Result<()> {
    let result = worker.retire();
    sessions.lock().unwrap().remove(&key);
    result
}

fn acknowledge(pipe: &mut File, status: u8) -> io::Result<()> {
    let _deadline = Deadline::arm(HANDSHAKE)?;
    pipe.write_all(&[status])?;
    let mut ack = [0];
    pipe.read_exact(&mut ack)?;
    if ack != [status] {
        return Err(io::Error::other("Broker handshake failed"));
    }
    Ok(())
}

fn handle(pipe: &mut File, sessions: &Sessions) -> io::Result<()> {
    let mut header = [0; 2];
    let mut key = [0; 32];
    {
        let _deadline = Deadline::arm(HANDSHAKE)?;
        pipe.read_exact(&mut header)?;
        pipe.read_exact(&mut key)?;
    }
    let [action, index] = header;
    let Some(role) = ROLES.get(index as usize) else {
        return Err(io::Error::other("Invalid broker role"));
    };
    let mut map = sessions.lock().unwrap();
    if matches!(map.get(&key), Some(None)) {
        drop(map);
        return acknowledge(pipe, b'B');
    }
    if action == b'C' {
        let Some(worker) = map.get_mut(&key).and_then(Option::take) else {
            drop(map);
            return acknowledge(pipe, b'A');
        };
        drop(map);
        release(sessions, key, worker)?;
        return acknowledge(pipe, b'C');
    }
    if action != b'O' {
        return Err(io::Error::other("Invalid broker action"));
    }
    if map.len() >= CAPACITY && !map.contains_key(&key) {
        drop(map);
        return acknowledge(pipe, b'F');
    }
    let existing = map.insert(key, None).flatten();
    drop(map);
    let (mut worker, status) = match Worker::acquire(existing, role) {
        Ok(pair) => pair,
        Err(e) => {
            sessions.lock().unwrap().remove(&key);
            return Err(e);
        }
    };
    if let Err(e) = acknowledge(pipe, status) {
        if status == b'R' {
            // A failed reconnect must not extend the previous idle deadline.
            sessions.lock().unwrap().insert(key, Some(worker));
        } else {
            release(sessions, key, worker)?;
        }
        return Err(e);
    }
    if !worker.forward(&mut BufReader::new(pipe)) {
        return release(sessions, key, worker);
    }
    worker.detached = Instant::now();
    sessions.lock().unwrap().insert(key, Some(worker));
    Ok(())
}

static WORKSPACE: OnceLock<std::path::PathBuf> = OnceLock::new();

fn serve(auto: bool) -> io::Result<()> {
    let endpoint = Arc::new(Endpoint::local()?);
    // Windows locks the current directory. Preserve the original workspace
    // for new workers without pinning a closed client's temporary directory.
    WORKSPACE
        .set(env::current_dir()?)
        .map_err(|_| io::Error::other("Broker already started"))?;
    env::set_current_dir(crate::assets())?;
    let sessions = Arc::new(Sessions::default());
    let pipes = (0..LISTENERS)
        .map(|n| endpoint.listen(n == 0))
        .collect::<io::Result<Vec<_>>>()?;
    for mut pipe in pipes {
        let endpoint = Arc::clone(&endpoint);
        let sessions = Arc::clone(&sessions);
        thread::Builder::new().spawn(move || loop {
            let raw = pipe.as_raw_handle();
            let connected = unsafe { ConnectNamedPipe(raw, null_mut()) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
            if connected && endpoint.verify_peer(raw, true).is_ok() {
                let _ = handle(&mut pipe, &sessions);
            }
            unsafe { DisconnectNamedPipe(raw) };
        })?;
    }
    let mut idle_since = Instant::now();
    loop {
        thread::sleep(Duration::from_secs(1));
        let mut map = sessions.lock().unwrap();
        if !map.is_empty() {
            idle_since = Instant::now();
        } else if auto && idle_since.elapsed() >= IDLE {
            return Ok(());
        }
        let expired: Vec<_> = map
            .iter_mut()
            .filter_map(|(&key, slot)| {
                slot.take_if(|worker| !worker.alive())
                    .map(|worker| (key, worker))
            })
            .collect();
        drop(map);
        for (key, worker) in expired {
            if release(&sessions, key, worker).is_err() {
                eprintln!("broker: failed to confirm expired worker shutdown");
            }
        }
    }
}

fn relay(pipe: &mut File) -> io::Result<()> {
    use std::sync::mpsc::{sync_channel, RecvTimeoutError};
    let (tx, rx) = sync_channel(4);
    thread::Builder::new().spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let row = request_frame(&mut input);
            let done = !matches!(row, Ok(Some(_)));
            if tx.send(row).is_err() || done {
                return;
            }
        }
    })?;
    let mut output = io::stdout().lock();
    let mut pipe = BufReader::new(pipe);
    let mut pending = PendingIds::default();
    let mut eof = false;
    loop {
        if pending.0.is_empty() && eof {
            return Ok(());
        }
        pending.check_age(WORKER_IO + TRANSFER * 3)?;
        if !pending.0.is_empty() && available(&pipe, pipe.get_ref().as_raw_handle())? {
            let _deadline = Deadline::arm(TRANSFER)?;
            let response = frame(&mut pipe, RESPONSE_LIMIT)?
                .ok_or_else(|| io::Error::other("Lost broker connection"))?;
            pending.remove(&response)?;
            output.write_all(&response)?;
            output.flush()?;
            continue;
        }
        if eof || pending.0.len() >= 32 {
            thread::sleep(Duration::from_millis(2));
            continue;
        }
        let next = if pending.0.is_empty() {
            rx.recv().map_err(|_| io::Error::other("Lost MCP input"))?
        } else {
            match rx.recv_timeout(Duration::from_millis(2)) {
                Ok(v) => v,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err(io::Error::other("Lost MCP input")),
            }
        };
        if let Some(request) = next? {
            if !notification(&request) {
                pending.add(&request)?;
                let _deadline = Deadline::arm(TRANSFER)?;
                pipe.get_mut().write_all(&request)?;
            }
        } else {
            eof = true;
        }
    }
}

fn client(close: bool, role: u8) -> io::Result<()> {
    let key = session_key(&env::var(SESSION).unwrap_or_default(), role)?;
    let Some(mut pipe) = Endpoint::local()?.connect(!close)? else {
        eprintln!("broker: no session to close");
        return Ok(());
    };
    let mut status = [0];
    {
        let _deadline = Deadline::arm(HANDSHAKE * 2)?;
        pipe.write_all(&[if close { b'C' } else { b'O' }, role])?;
        pipe.write_all(&key)?;
        pipe.read_exact(&mut status)?;
        pipe.write_all(&status)?;
    }
    match status[0] {
        b'B' => {
            return Err(io::Error::other(
                "Broker session already attached or draining",
            ))
        }
        b'F' => return Err(io::Error::other("Broker session limit reached")),
        b'C' if close => eprintln!("broker: closed"),
        b'A' if close => eprintln!("broker: no session to close"),
        b'N' if !close => {
            eprintln!("broker: fresh; previous jobs, replies and edit versions not recovered")
        }
        b'R' if !close => eprintln!("broker: resumed; disconnected replies are not replayed"),
        _ => return Err(io::Error::other("Invalid broker handshake")),
    }
    if !close {
        relay(&mut pipe).map_err(|_| {
            io::Error::other("Broker transport lost; outstanding effects unknown. Reconnect and verify before retrying")
        })?;
    }
    Ok(())
}

pub fn entry() -> io::Result<bool> {
    let mut args = env::args_os().skip(1);
    let Some(mode) = args.next() else {
        return Ok(false);
    };
    match mode.to_str() {
        Some("--broker" | "--broker-auto") if args.next().is_none() => {
            serve(mode == "--broker-auto")?;
        }
        Some("--broker-client" | "--broker-close") => {
            let role = match args.next() {
                None => 0,
                Some(s) if s == "codex" => 1,
                Some(s) if s == "claude" => 2,
                _ => return Err(io::Error::other("Expected optional codex or claude role")),
            };
            if args.next().is_some() {
                return Err(io::Error::other("Unexpected broker arguments"));
            }
            client(mode == "--broker-close", role)?;
        }
        Some(s) if s.starts_with("--broker") => {
            return Err(io::Error::other("Invalid broker arguments"));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disarming_removes_only_this_threads_budget() {
        let id = unsafe { GetCurrentThreadId() };
        let armed = || PENDING.lock().unwrap().iter().any(|entry| entry.id == id);
        assert!(!armed());
        let limit = Deadline::arm(HANDSHAKE).unwrap();
        assert!(armed());
        drop(limit);
        assert!(!armed());
        assert!(request_frame(&mut io::empty()).unwrap().is_none());
        assert!(!armed());
    }

    #[test]
    fn session_must_be_explicit_random_and_role_scoped() {
        let id = Uuid::new_v4().to_string();
        let key = session_key(&id, 1).unwrap();
        assert_eq!(key, session_key(&id.to_uppercase(), 1).unwrap());
        assert_ne!(key, session_key(&id, 2).unwrap());
        assert_ne!(key, session_key(&Uuid::new_v4().to_string(), 1).unwrap());
        for bad in ["", "default", "00000000-0000-0000-0000-000000000000"] {
            assert!(session_key(bad, 1).is_err());
        }
    }

    #[test]
    fn only_native_notifications_have_no_reply() {
        assert!(notification(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        ));
        assert!(!notification(
            br#"{"jsonrpc":"2.0","method":"ping","id":null}"#
        ));
        assert!(!notification(br#"{"method":"ping"}"#));
        assert!(!notification(b"oops"));
    }

    #[test]
    fn incomplete_and_oversized_frames_never_reach_the_worker() {
        assert!(frame(&mut &b"abcd\n"[..], 4).is_err());
        assert!(frame(&mut &b"abc"[..], 4).is_err());
        assert_eq!(frame(&mut &b"abc\n"[..], 4).unwrap().unwrap(), b"abc\n");
        assert!(frame(&mut io::empty(), 4).unwrap().is_none());
    }
}
