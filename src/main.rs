//! Bounded JSON-RPC transport for native and composite stdio tools.
mod acceptance;
mod broker;
mod capacity;
mod compact;
mod installation;
mod logbook;
mod quick_git;
mod wait;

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
mod impact;
mod ledger;
mod metrics;
mod pipeline;
mod policy;
mod recovery;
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

fn valid(v: &Value, s: &Value, root: &Value) -> bool {
    if let Some(reference) = s["$ref"].as_str() {
        return root
            .pointer(&reference[1..])
            .is_some_and(|x| valid(v, x, root));
    }
    if let Some(list) = s["anyOf"].as_array() {
        return list.iter().any(|x| valid(v, x, root));
    }
    if let Some(list) = s["enum"].as_array() {
        return list.contains(v);
    }
    match s["type"].as_str() {
        Some("object") => {
            let Some(obj) = v.as_object() else {
                return false;
            };
            if let Some(req) = s["required"].as_array() {
                if req.iter().any(|k| !obj.contains_key(k.as_str().unwrap())) {
                    return false;
                }
            }
            if s.get("properties").is_none() && s["additionalProperties"] != false {
                return true;
            }
            obj.iter()
                .all(|(k, v)| s["properties"].get(k).is_some_and(|f| valid(v, f, root)))
        }
        Some("array") => v.as_array().is_some_and(|a| {
            a.len() >= s["minItems"].as_u64().unwrap_or(0) as usize
                && a.len() <= s["maxItems"].as_u64().unwrap_or(u64::MAX) as usize
                && a.iter().all(|x| valid(x, &s["items"], root))
        }),
        Some("integer") => v.as_i64().is_some_and(|n| {
            n >= s["minimum"].as_i64().unwrap_or(i64::MIN)
                && n <= s["maximum"].as_i64().unwrap_or(i64::MAX)
        }),
        Some("boolean") => v.is_boolean(),
        Some("string") => v.as_str().is_some_and(|t| {
            let len = t.chars().count() as u64;
            len >= s["minLength"].as_u64().unwrap_or(0)
                && len <= s["maxLength"].as_u64().unwrap_or(u64::MAX)
        }),
        Some("null") => v.is_null(),
        _ => false,
    }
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
                if policy::in_scope(p)
                    && policy::scripted_write(cmd)
                    && p.ancestors().any(|d| d.join(".git").exists())
                {
                    return Ok(
                        json!({"exit_code":-1,"stdout":"","stderr":"Use edit_snapshot then batch_edit for assigned source edits; do not write via shell","truncated":false}),
                    );
                }
            }
            shell::dispatch(tool, args)
        }
        _ => Err("unknown tool".into()),
    }
}

fn request(mut msg: Value) {
    let Some(id) = msg.get("id").cloned() else {
        return;
    };
    let params = msg["params"].take();
    match msg["method"].as_str().unwrap_or("") {
        "initialize" => {
            let v = match params["protocolVersion"].as_str() {
                Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => v,
                _ => "2025-11-25",
            };
            reply(
                &id,
                json!({"protocolVersion":v,"capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"pwsh_pool","version":env!("CARGO_PKG_VERSION")},"instructions":if compact_mode(){json!("Use op to select an operation. Wait by job_id. Keep normal approvals.")}else{schema()["instructions"].clone()}}),
            );
        }
        "ping" => reply(&id, json!({})),
        "tools/list" if compact_mode() => reply(&id, json!({"tools":compact::schema()})),
        "tools/list" => reply(&id, json!({"tools":schema()["tools"]})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let (tool, mut args) = if compact_mode() {
                match compact::expand(name, &params["arguments"]) {
                    Ok(pair) => pair,
                    Err(e) => return error(&id, -32602, &e),
                }
            } else {
                (name.to_owned(), params["arguments"].clone())
            };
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
                    json!({"content":[{"type":"text","text":"Invalid tool arguments"}],"isError":true}),
                );
            }
            if ACTIVE.fetch_add(1, Ordering::AcqRel) >= 32 {
                ACTIVE.fetch_sub(1, Ordering::Release);
                return error(&id, -32000, "Too many pending requests");
            }
            let callback = id.clone();
            if thread::Builder::new()
                .spawn(move || {
                    let result = std::panic::catch_unwind(|| runtime::execute(&tool, &args));
                    let (body,failed)=match result{
                        Ok((obj,failed))=>(obj.to_string(),failed),
                        Err(_)=>(json!({"ok":false,"error":"Internal error. Check actual effects before retrying.","do_not_retry_edit":true}).to_string(),true)
                    };
                    reply(
                        &callback,
                        json!({"content":[{"type":"text","text":body}],"isError":failed}),
                    );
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
