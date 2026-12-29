//! Optional providers use a private workspace. No client arguments select a binary.
use crate::{graph, shell};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, BufRead, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[path = "serena.rs"]
mod serena;

pub(super) struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self, String> {
        let p = env::temp_dir().join(format!("pwsh-pool-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&p).map_err(|_| "Cannot create isolated workspace")?;
        Ok(Self(p))
    }
    fn command(&self, var: &str) -> Result<Command, String> {
        let path = PathBuf::from(
            env::var_os(var).ok_or_else(|| format!("Set {var} to a trusted executable"))?,
        );
        if !path.is_absolute()
            || !path.is_file()
            || !path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        {
            return Err(format!("Expected absolute executable path in {var}"));
        }
        let mut cmd = Command::new(path);
        cmd.current_dir(&self.0)
            .creation_flags(0x08000000)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for k in [
            "SYSTEMROOT",
            "WINDIR",
            "PATH",
            "COMSPEC",
            "PATHEXT",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "PROCESSOR_ARCHITECTURE",
            "SYSTEMDRIVE",
            "NUMBER_OF_PROCESSORS",
            "LANG",
        ] {
            if let Some(v) = env::var_os(k) {
                cmd.env(k, v);
            }
        }
        for k in [
            "TEMP",
            "TMP",
            "USERPROFILE",
            "HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "SERENA_HOME",
        ] {
            let dir = self.0.join(k);
            fs::create_dir_all(&dir).map_err(|_| "Isolated directory unavailable")?;
            cmd.env(k, dir);
        }
        cmd.env("PYTHONUTF8", "1").env("PYTHONNOUSERSITE", "1");
        Ok(cmd)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.parent() == Some(env::temp_dir().as_path())
            && self
                .0
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("pwsh-pool-"))
        {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

struct Managed {
    child: Child,
    tree: shell::Tree,
}
impl Managed {
    fn spawn(cmd: &mut Command) -> Result<Self, String> {
        let mut child = cmd.spawn().map_err(|_| "Cannot launch provider")?;
        match shell::attach(&child) {
            Ok(job) => Ok(Self {
                child,
                tree: Arc::new(Mutex::new(Some(job))),
            }),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err("Cannot supervise provider".into())
            }
        }
    }
}
impl Drop for Managed {
    fn drop(&mut self) {
        shell::close_tree(&self.tree);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn mirror(root: &Path, out: &Path, paths: impl Iterator<Item = String>) -> Result<(), String> {
    let mut bytes = 0usize;
    for p in paths {
        if !graph::safe_relative(&p) {
            return Err("Invalid script path".into());
        }
        let content = graph::read_script(&root.join(&p))?;
        bytes += content.len();
        if bytes > 128 * 1024 * 1024 {
            return Err("Script set too large".into());
        }
        let dest = out.join(p);
        fs::create_dir_all(dest.parent().unwrap())
            .and_then(|_| fs::write(dest, content))
            .map_err(|_| "Cannot prepare provider workspace")?;
    }
    Ok(())
}

fn rebuild() -> Result<(), String> {
    if !graph::needs_refresh()? {
        return Ok(());
    }
    let root = graph::game()?;
    let before = graph::scan(&root, None)?;
    if before.is_empty() {
        return Ok(());
    }
    let dir = Scratch::new()?;
    let input = dir.0.join("game");
    mirror(&root, &input, before.keys().cloned())?;
    let mut cmd = dir.command("PWSH_POOL_GRAPHIFY")?;
    cmd.current_dir(&input)
        .arg("update")
        .arg(&input)
        .arg("--no-cluster");
    let mut p = Managed::spawn(&mut cmd)?;
    let start = Instant::now();
    loop {
        if STOP.load(Ordering::Acquire) || start.elapsed() > Duration::from_secs(90) {
            return Err("Graphify update cancelled".into());
        }
        match p.child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            _ => return Err("Graphify update failed".into()),
        }
    }
    let file = input.join("graphify-out/graph.json");
    let graph: Value = serde_json::from_reader(
        fs::File::open(file)
            .map_err(|_| "Missing graph")?
            .take(128 * 1024 * 1024),
    )
    .map_err(|_| "Malformed graph")?;
    if graph::scan(&root, None)? != before {
        return Err("Sources changed during indexing".into());
    }
    graph::install(graph)
}

static STOP: AtomicBool = AtomicBool::new(false);
static WORKER: Mutex<Option<(Instant, thread::JoinHandle<()>)>> = Mutex::new(None);
pub fn schedule() {
    if env::var_os("PWSH_POOL_GRAPHIFY").is_none() || STOP.load(Ordering::Acquire) {
        return;
    }
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if worker
        .as_ref()
        .is_some_and(|(t, h)| t.elapsed() < Duration::from_secs(3) || !h.is_finished())
    {
        return;
    }
    if let Ok(handle) = thread::Builder::new().spawn(|| {
        if !matches!(std::panic::catch_unwind(rebuild), Ok(Ok(()))) && !STOP.load(Ordering::Acquire)
        {
            eprintln!("Graphify refresh unavailable. Using bounded local evidence.");
        }
    }) {
        *worker = Some((Instant::now(), handle));
    }
}

const OVERVIEW: &str = "get_symbols_overview";
pub fn symbols(tool: &str, a: &Value) -> Result<Value, String> {
    if env::var_os("PWSH_POOL_SERENA").is_some() {
        return serena::query(tool, a);
    }
    let mut result = crate::symbols::call(tool, a)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("engine".into(), json!("rust-static"));
    }
    Ok(result)
}
pub fn shutdown() {
    STOP.store(true, Ordering::Release);
    if let Some((_, handle)) = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = handle.join();
    }
    serena::close();
}

fn tools() -> Value {
    let mut list = vec![];
    for name in [OVERVIEW, "find_symbol", "find_referencing_symbols"] {
        let mut props = json!({"relative_path":{"type":"string"}});
        let mut required = vec!["relative_path"];
        if name != OVERVIEW {
            props["name_path"] = json!({"type":"string"});
            required.push("name_path");
        }
        list.push(json!({"name":name,"description":"Directory-scoped GDScript symbols. Static candidates unless an external provider is configured.","inputSchema":{"type":"object","additionalProperties":false,"required":required,"properties":props}}));
    }
    json!({"tools":list})
}
pub fn serve() -> io::Result<()> {
    let mut reader = io::stdin().lock();
    loop {
        let mut line = Vec::new();
        if reader.by_ref().take(65537).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.len() > 65536 {
            break;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let Some(id) = msg.get("id") else { continue };
        let p = &msg["params"];
        let result = match msg["method"].as_str().unwrap_or("") {
            "initialize" => {
                json!({"protocolVersion":p["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"pool-symbols","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => tools(),
            "tools/call" => {
                let (text, error) = match symbols(p["name"].as_str().unwrap_or(""), &p["arguments"])
                {
                    Ok(v) => (v.to_string(), false),
                    Err(e) => (e, true),
                };
                json!({"content":[{"type":"text","text":text}],"isError":error})
            }
            _ => {
                crate::error(id, -32601, "Method not found");
                continue;
            }
        };
        crate::reply(id, result)
    }
    shutdown();
    Ok(())
}
