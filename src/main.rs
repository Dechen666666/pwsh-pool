//! Bounded JSON-RPC transport for native and composite stdio tools.
mod acceptance;
mod background;
mod bell;
mod broker;
mod capacity;
mod compact;
mod compat;
mod coverage;
mod finish;
mod flow;
mod installation;
mod logbook;
mod quick_git;
mod validation;
mod wait;

pub(crate) use validation::{valid, validation_error};

fn compact_mode() -> bool {
    std::env::args_os().len() == 1 || std::env::args_os().skip(1).any(|arg| arg == "--compact")
}
mod auto_graph;
mod bridge;
mod checks;
mod context;
mod dispatch;
mod editor;
mod files;
mod graph;
mod guard;
mod guide;
mod impact;
mod ledger;
mod metrics;
mod pipeline;
mod policy;
mod progress;
mod receipts;
mod recovery;
mod resume;
mod routing;
mod runtime;
mod schedule;
mod shell;
mod skills;
mod spec;
mod symbols;
mod transaction;

use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        OnceLock,
    },
    thread,
};

const LIMIT: u64 = 16 * 1024 * 1024;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
fn assets() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        std::env::current_exe()
            .expect("executable path")
            .parent()
            .expect("executable directory")
            .to_owned()
    })
    .clone()
}
fn schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        let mut spec: Value =
            serde_json::from_str(include_str!("schemas.json")).expect("embedded tools");
        let tools = spec["tools"].as_array_mut().expect("tool list");
        let mut context = tools.iter().find(|t| t["name"] == "inspect_files").unwrap()
            ["inputSchema"].clone();
        // Both tools use the same Slice definition. References resolve at the root.
        context.as_object_mut().unwrap().remove("$defs");
        context["properties"].as_object_mut().unwrap().remove("cwd");
        context["required"] = json!([]);
        context["title"] = json!("Related read-only context");
        context["description"] = json!("Optional inspect_files in this root. Advisory only, not versioned. Check inspect.exit_code, skipped and truncated.");
        let snapshot = tools.iter_mut().find(|t| t["name"] == "edit_snapshot").unwrap();
        snapshot["inputSchema"]["properties"]["inspect"] = context;
        tools.push(dispatch::schema());
        spec::extend(tools);
        spec["instructions"] = json!("Use inspect_files for mixed reads, read_files or search_files for single-purpose requests. For authorized edits pass the version from read_files or inspect_files to batch_edit on this connection. Use edit_snapshot for new files or a missing or stale version. verified=true includes disk readback. Use absolute cwd and keep normal approvals.");
        spec
    })
}
fn send(msg: Value) {
    let Ok(mut wire) = serde_json::to_vec(&msg) else {
        return;
    };
    wire.push(b'\n');
    let mut out = io::stdout().lock();
    if out.write_all(&wire).and_then(|_| out.flush()).is_err() {
        // A disconnected reader must not terminate another worker mid-commit.
        return;
    }
}
fn error(id: &Value, code: i32, msg: &str) {
    send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}}))
}
fn reply(id: &Value, result: Value) {
    send(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn blocked_write(p: &Path, cmd: &str) -> bool {
    policy::in_scope(p)
        && policy::scripted_write(cmd)
        && p.ancestors().any(|d| d.join(".git").exists())
}

fn call(tool: &str, args: &Value) -> Result<Value, String> {
    let mut filtered;
    let args = if tool == "edit_snapshot" {
        filtered = args.clone();
        if let Some(fields) = filtered.as_object_mut() {
            fields.remove("focus_reason");
            fields.remove("agent_id");
        }
        &filtered
    } else {
        args
    };
    match tool {
        "wait_for" => wait::dispatch(args),
        "plan_tasks" => dispatch::plan(args),
        "edit_snapshot" if args.get("inspect").is_some() => {
            let mut request = args.clone();
            let mut inspect = request.as_object_mut().unwrap().remove("inspect").unwrap();
            inspect["cwd"] = request["cwd"].clone();
            // Finish the advisory search before allocating the expiring version.
            let context = files::dispatch("inspect_files", &inspect)?;
            let mut snapshot = editor::dispatch(tool, &request)?;
            if snapshot["ok"] == true {
                snapshot["inspect"] = context;
            }
            Ok(snapshot)
        }
        "edit_snapshot" | "batch_edit" => editor::dispatch(tool, args),
        "read_files" | "search_files" | "inspect_files" => files::dispatch(tool, args),
        "run_short" | "start_long" | "job" => {
            if tool != "job" {
                let p = Path::new(args["cwd"].as_str().unwrap_or(""));
                let cmd = args["command"].as_str().unwrap_or("");
                if blocked_write(p, cmd) {
                    return Ok(
                        json!({"exit_code":-1,"stdout":"","stderr":"Use batch_edit with the version from read_files or inspect_files. Use edit_snapshot then batch_edit when no current version is available. Do not write via shell.","truncated":false}),
                    );
                }
            }
            shell::dispatch(tool, args)
        }
        _ => Err("unknown tool".into()),
    }
}

// Claude can send only PreToolUse events here. A verdict is not an execution
// token: the actual tool call always passes normal validation and routing.
fn preflight_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        compact_mode()
            && std::env::args_os()
                .skip(1)
                .any(|a| a == "--claude-preflight")
    })
}

fn compact_tools(preflight: bool) -> Vec<Value> {
    let mut tools = compact::schema();
    if preflight {
        tools.push(json!({
            "name":"preflight",
            "description":"Claude PreToolUse handler only. Never call manually.",
            "annotations":{"readOnlyHint":true,"destructiveHint":false},
            "inputSchema":{"type":"object","additionalProperties":false,
                "properties":{
                    "hook_event_name":{"type":"string","enum":["PreToolUse"]},
                    "cwd":{"type":"string"},"tool_name":{"type":"string"},
                    "tool_input":{"anyOf":[{"type":"object"},{"type":"string"}]},
                    "agent_id":{"type":["string","null"]}
                },
                "required":["hook_event_name","cwd","tool_name","tool_input"]
            }
        }));
    }
    tools
}

fn request(mut msg: Value) {
    let Some(id) = msg.get("id").cloned() else {
        return;
    };
    let params = msg["params"].take();
    let method = msg["method"].as_str().unwrap_or("");
    let modern = background::modern(&params);
    if background::enabled() && background::control(&id, method, &params) {
        return;
    }
    match method {
        "initialize" => {
            let v = match params["protocolVersion"].as_str() {
                Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => v,
                _ => "2025-11-25",
            };
            reply(
                &id,
                json!({"protocolVersion":v,"capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"pwsh_pool","version":"13"},"instructions":if compact_mode(){json!("Before reading, checking or editing, identify the unresolved question and which result would change your next action. Reuse current evidence. Skip redundant work, not required verification. Stop editing when acceptance holds. Use op for grouped tools. Subagents with independent work: wait job background=true wait_ms=120000, then resume via wait_id. Collect every required job before finishing. Use context_pack before broad reads. Graph guides contain excerpts, not edit snapshots. Use verification.missing to plan required checks before a long run. Budget counts all reads. For necessary review only, use focus_reason: final:gap | action | criterion. Define locked requirements before multi-step work. Use task.closeout.ready_parallel and linked run_batch for independent checks and candidate builds. Compare every strict goal and refresh task stage=finish before delivery. No publishing without permission. Only do necessary independent work during tests, then collect original job IDs. Deliver when required evidence is complete. Keep normal approvals.")}else{schema()["instructions"].clone()}}),
            );
        }
        "ping" => reply(&id, json!({})),
        "tools/list" if compact_mode() => reply(
            &id,
            background::complete(json!({"tools":compact_tools(preflight_enabled())}), modern),
        ),
        "tools/list" => reply(&id, json!({"tools":schema()["tools"]})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            if name == "preflight" && preflight_enabled() {
                let verdict = std::panic::catch_unwind(|| skills::evaluate(&params["arguments"]))
                    .unwrap_or_else(|_| skills::evaluate(&Value::Null));
                return reply(
                    &id,
                    json!({"content":[{"type":"text","text":verdict.to_string()}],"isError":false}),
                );
            }
            let (tool, mut args) = if compact_mode() {
                match compact::expand(name, &params["arguments"]) {
                    Ok(pair) => pair,
                    Err(e) => return error(&id, -32602, &e),
                }
            } else {
                (name.to_owned(), params["arguments"].clone())
            };
            let worker =
                params["_meta"]["agentId"].is_string() || params["_meta"]["agent_id"].is_string();
            let background_wait = name == "wait"
                && ((background::enabled() && args["background"] != false)
                    || (worker
                        && matches!(tool.as_str(), "job" | "collect_jobs")
                        && args["background"] != false
                        && args["wait_ms"].as_u64().unwrap_or(0) >= 5000)
                    || args["background"] == true
                    || args["auto_renew"] == true
                    || args["job_id"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("wait-")));
            let adjusted = compat::normalize(&tool, &mut args, background_wait);
            let Some(def) = schema()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
            else {
                return error(&id, -32602, "unknown tool");
            };
            let shape = &def["inputSchema"];
            if args.is_object() && shape["properties"].get("agent_id").is_some() {
                if let Some(agent) = params["_meta"]["agent_id"]
                    .as_str()
                    .or_else(|| params["_meta"]["agentId"].as_str())
                    .filter(|id| !id.trim().is_empty() && id.len() <= 128)
                {
                    args["agent_id"] = json!(agent);
                }
            }
            if !valid(&args, shape, shape) {
                return reply(
                    &id,
                    json!({"content":[{"type":"text","text":validation_error(&args, shape, shape)}],"isError":true}),
                );
            }
            if !background_wait && matches!(tool.as_str(), "job" | "collect_jobs") {
                if let Some(fields) = args.as_object_mut() {
                    fields.remove("background");
                    fields.remove("auto_renew");
                }
            }
            if ACTIVE.fetch_add(1, Ordering::AcqRel) >= 32 {
                ACTIVE.fetch_sub(1, Ordering::Release);
                return error(&id, -32000, "Too many pending requests");
            }
            let callback = id.clone();
            // Explicit tickets let subagents proceed even on clients that synchronously
            // resolve native MCP tasks before yielding control to a worker.
            let name_is_stats = name == "stats";
            let owner = background::owner(&params["_meta"]);
            let client_tasks =
                background::supports(&params) && args["background"] != true && !worker;
            if thread::Builder::new()
                .spawn(move || {
                    let result = std::panic::catch_unwind(|| {
                        if background_wait {
                            return background::submit(&tool, &args, client_tasks, owner);
                        }
                        let (mut body, failed) = runtime::execute(&tool, &args);
                        if let Some(hint) = adjusted {
                            body["adjustment"] = json!(hint);
                        }
                        // Unattributed calls can share a connection. Leave their
                        // reminders to session hooks or the explicit stats inbox.
                        if compact_mode() && (owner.is_some() || name_is_stats) {
                            background::remind(&mut body, owner);
                        }
                        background::content(body, failed)
                    }).unwrap_or_else(|_| background::content(
                        json!({"ok":false,"error":"Internal error. Inspect effects before retrying.","do_not_retry_edit":true}),true));
                    reply(&callback, background::complete(result, modern));
                    ACTIVE.fetch_sub(1, Ordering::Release);
                })
                .is_err()
            {
                ACTIVE.fetch_sub(1, Ordering::Release);
                error(&id, -32603, "Cannot start worker")
            }
        }
        _ => error(&id, -32601, "Method not found"),
    }
}

fn receive(mut stream: impl BufRead) -> io::Result<()> {
    loop {
        let mut line = Vec::new();
        if (&mut stream).take(LIMIT + 1).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.len() as u64 > LIMIT {
            error(&Value::Null, -32600, "Request too large");
            break;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(v) if v["jsonrpc"] == "2.0" && v["method"].is_string() => request(v),
            Ok(_) => error(&Value::Null, -32600, "Invalid request"),
            Err(_) => error(&Value::Null, -32700, "Invalid JSON"),
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--wait-ready")) {
        if let Some(id) = bell::notify() {
            eprintln!("后台等待已结束。请用 pwsh_pool.wait op=job job_id={id} 读取结果，先处理失败，仅继续等待未完成项。不要重交原命令。");
            std::process::exit(2);
        }
        return Ok(());
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--resume")) {
        resume::hook();
        return Ok(());
    }
    installation::load()?;
    if broker::entry()? {
        return Ok(());
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--index")) {
        let cwd = std::env::args_os()
            .nth(2)
            .map(PathBuf::from)
            .unwrap_or(std::env::current_dir()?);
        let graph = auto_graph::fetch(&cwd, std::time::Duration::from_secs(105))
            .map_err(io::Error::other)?;
        println!(
            "{}",
            json!({"engine":graph["engine"], "indexed_files":graph["indexed_files"],
            "input_files":graph["input_files"], "partial":graph["partial"],
            "nodes":graph["nodes"].as_array().map(Vec::len), "links":graph["links"].as_array().map(Vec::len)})
        );
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--assist") {
        let event: Value = serde_json::from_reader(io::stdin().lock().take(LIMIT))?;
        if let Some(response) = skills::hook(&event) {
            send(response);
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--symbols") {
        return bridge::serve();
    }
    if std::env::args().nth(1).as_deref() == Some("--route") {
        if routing::route(&std::env::args().nth(2).unwrap_or_default()).is_err() {
            eprintln!("Cannot verify tool input. Stop and inspect the routing configuration.");
            std::process::exit(2);
        }
        return Ok(());
    }
    auto_graph::remember_cwd();
    std::env::set_current_dir(assets())?;
    shell::warm();
    bridge::schedule();
    // A failed pipe read must drain pending writes just like clean EOF.
    let result = receive(io::stdin().lock());
    while ACTIVE.load(Ordering::Acquire) != 0 {
        thread::sleep(std::time::Duration::from_millis(2));
    }
    shell::shutdown();
    bridge::shutdown();
    result
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn preflight_is_opt_in_and_separate_from_execution() {
        assert_eq!(compact_tools(false).len(), 8);
        let opted_in = compact_tools(true);
        assert_eq!(opted_in.len(), 9);
        assert_eq!(opted_in.last().unwrap()["name"], "preflight");
        assert!(compact::expand("preflight", &json!({})).is_err());
    }

    #[test]
    fn inspect_cannot_change_snapshot_root() {
        let shape = &schema()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "edit_snapshot")
            .unwrap()["inputSchema"];
        let mut v = json!({"cwd":"x","files":[{"path":"a.rs"}],
            "inspect":{"files":[{"path":"b.rs"}],"patterns":["a"]}});
        assert!(valid(&v, shape, shape));
        v["inspect"]["cwd"] = json!("y");
        assert!(!valid(&v, shape, shape));
    }

    #[test]
    fn input_error_propagates() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        assert_eq!(
            receive(io::BufReader::new(Broken)).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
