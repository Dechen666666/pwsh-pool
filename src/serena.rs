//! Directory-scoped, read-only GDScript LSP. One warm pair per connection.
use super::*;
use std::{
    collections::BTreeMap,
    io::BufReader,
    net::{TcpListener, TcpStream},
    process::ChildStdout,
};

type Stamp = BTreeMap<String, (u64, u64, u64)>;
type Reply = Result<Value, String>;
static STATE: Mutex<Option<Session>> = Mutex::new(None);
struct Session {
    cli: Managed,
    _editor: Managed,
    _home: Scratch,
    stdout: BufReader<ChildStdout>,
    id: u64,
    files: Stamp,
    last: Instant,
}

fn write(path: PathBuf, data: &str) -> Result<(), String> {
    fs::create_dir_all(path.parent().unwrap())
        .and_then(|_| fs::write(path, data))
        .map_err(|_| "Cannot initialize LSP scratch directory".into())
}
impl Session {
    fn start(game: &Path, files: Stamp) -> Result<Self, String> {
        let home = Scratch::new()?;
        let root = home.0.join("project");
        mirror(game, &root, files.keys().cloned())?;
        write(root.join("project.godot"),"config_version=5\n[application]\nconfig/name=\"Symbols\"\nconfig/features=PackedStringArray(\"4.7\")\n")?;
        write(
            root.join(".serena/project.yml"),
            "project_name: Symbols\nlanguage_servers: [gdscript]\nread_only: true\n",
        )?;
        let sockets = (0..3)
            .map(|_| TcpListener::bind(("127.0.0.1", 0)))
            .collect::<io::Result<Vec<_>>>()
            .map_err(|_| "No spare LSP ports")?;
        let ports = sockets
            .iter()
            .map(|s| s.local_addr().map(|a| a.port().to_string()))
            .collect::<io::Result<Vec<_>>>()
            .map_err(|_| "Cannot reserve LSP ports")?;
        let addr = sockets[0].local_addr().map_err(|_| "LSP unavailable")?;
        write(home.0.join("SERENA_HOME/serena_config.yml"), &format!("projects: []\nshow_fatal_errors_on_startup: false\nls_specific_settings:\n  gdscript:\n    port: {}\n    request_timeout: 4.0\n",ports[0]))?;
        let mut cmd = home.command("PWSH_POOL_GODOT")?;
        cmd.current_dir(&root)
            .args(["--headless", "--editor", "--recovery-mode", "--path"])
            .arg(&root)
            .args([
                "--lsp-port",
                &ports[0],
                "--dap-port",
                &ports[1],
                "--debug-server",
                &format!("tcp://127.0.0.1:{}", ports[2]),
                "--max-fps",
                "90",
            ]);
        drop(sockets);
        let mut editor = Managed::spawn(&mut cmd)?;
        let t = Instant::now();
        while TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err() {
            if t.elapsed() > Duration::from_secs(9) || !matches!(editor.child.try_wait(), Ok(None))
            {
                return Err("Godot LSP unavailable".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let mut cmd = home.command("PWSH_POOL_SERENA")?;
        cmd.current_dir(&root)
            .args(["start-mcp-server", "--project"])
            .arg(&root)
            .args([
                "--context",
                "codex",
                "--agent-interface",
                "tools",
                "--enable-web-dashboard",
                "false",
                "--open-web-dashboard",
                "false",
                "--tool-timeout",
                "12",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut cli = Managed::spawn(&mut cmd)?;
        let stdout = BufReader::new(cli.child.stdout.take().ok_or("Missing Serena stream")?);
        let mut session = Self {
            cli,
            _editor: editor,
            _home: home,
            stdout,
            id: 0,
            files,
            last: Instant::now(),
        };
        session.rpc("initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"pwsh-pool","version":env!("CARGO_PKG_VERSION")}}))?;
        session.send(json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}))?;
        Ok(session)
    }
    fn send(&mut self, req: Value) -> Result<(), String> {
        let pipe = self.cli.child.stdin.as_mut().ok_or("Serena stopped")?;
        writeln!(pipe, "{req}").map_err(|_| "Serena disconnected".into())
    }
    fn rpc(&mut self, method: &str, params: Value) -> Reply {
        self.id += 1;
        let tree = self.cli.tree.clone();
        shell::timed(&tree, Instant::now() + Duration::from_secs(10), || {
            self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))?;
            loop {
                let mut buf = Vec::new();
                let n = self
                    .stdout
                    .by_ref()
                    .take(1048577)
                    .read_until(b'\n', &mut buf)
                    .map_err(|_| "Serena read error")?;
                if n == 0 || n > 1048576 {
                    return Err("Incomplete Serena response".into());
                }
                let mut msg: Value =
                    serde_json::from_slice(&buf).map_err(|_| "Invalid MCP response")?;
                if msg["id"] == self.id {
                    if msg.get("error").is_some() || msg["result"]["isError"] == true {
                        return Err("Serena query rejected".into());
                    }
                    return Ok(msg["result"].take());
                }
            }
        })
        .ok_or("Serena timeout")?
    }
}

pub fn close() {
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}
pub fn query(tool: &str, a: &Value) -> Reply {
    let (rel, name) = crate::symbols::arguments(tool, a)?;
    let (scope, _) = rel.rsplit_once('/').ok_or("Select a script below game/")?;
    let game = graph::game()?;
    let files = graph::scripts(&game, scope)?;
    if !files.contains_key(&rel) {
        return Err("Unknown script".into());
    }
    let mut state = STATE
        .try_lock()
        .map_err(|_| "Another symbol request is active")?;
    if state
        .as_ref()
        .is_none_or(|s| s.files != files || s.last.elapsed() > Duration::from_secs(90))
    {
        *state = None;
        *state = Some(Session::start(&game, files)?);
        thread::spawn(|| loop {
            thread::sleep(Duration::from_secs(90));
            let mut slot = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_none_or(|s| s.last.elapsed() >= Duration::from_secs(90))
            {
                *slot = None;
                break;
            }
        });
    }
    let s = state.as_mut().unwrap();
    let args = match tool {
        OVERVIEW => json!({"relative_path":rel,"depth":1}),
        "find_symbol" => json!({"relative_path":rel,"name_path_pattern":name,"include_body":false}),
        _ => json!({"relative_path":rel,"name_path":name}),
    };
    let res = s.rpc("tools/call", json!({"name":tool,"arguments":args}));
    s.last = Instant::now();
    let value = match res {
        Ok(value) => value,
        Err(err) => {
            *state = None;
            return Err(err);
        }
    };
    if s.files != graph::scripts(&game, scope)? {
        *state = None;
        return Err("Serena unavailable or source changed".into());
    }
    let text = value["content"][0]["text"]
        .as_str()
        .ok_or("Missing Serena response")?;
    if text.len() > 32768 {
        return Err("Narrow the symbol query".into());
    }
    serde_json::from_str(text).map_err(|_| "Serena did not return structured symbols".into())
}
