//! End-to-end contract tests. Only synthetic files enter the child process.
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
};
struct Sandbox(PathBuf);
impl Sandbox {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("pool-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(p.join("game/systems")).unwrap();
        fs::create_dir(p.join("local")).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(
                p.join(format!("game/systems/{name}.gd")),
                "extends Node\nfunc apply_snapshot():\n    pass\n",
            )
            .unwrap();
        }
        Self(p)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
struct Client {
    child: Child,
    reader: BufReader<ChildStdout>,
    seq: u32,
}
impl Drop for Client {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
impl Client {
    fn start(dir: &Path, role: &str) -> Self {
        Self::launch(dir, Command::new(env!("CARGO_BIN_EXE_pwsh-pool")).arg(role))
    }
    fn launch(dir: &Path, command: &mut Command) -> Self {
        let mut child = command
            .env("PWSH_POOL_PROJECT_ROOT", dir)
            .env("LOCALAPPDATA", dir.join("local"))
            .env_remove("PWSH_POOL_SERENA")
            .env_remove("PWSH_POOL_GRAPHIFY")
            .env_remove("PWSH_POOL_GRAPH_PATH")
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let mut cli = Self {
            child,
            reader,
            seq: 0,
        };
        cli.rpc("initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}));
        cli
    }
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.seq += 1;
        let msg = json!({"jsonrpc":"2.0","method":method,"params":params,"id":self.seq});
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
        let mut row = String::new();
        self.reader.read_line(&mut row).unwrap();
        let v: Value = serde_json::from_str(&row).unwrap();
        assert_eq!(v["id"], self.seq);
        assert!(v.get("error").is_none(), "{v}");
        v["result"].clone()
    }
    fn tool(&mut self, name: &str, args: Value) -> Value {
        let v = self.rpc("tools/call", json!({"name":name,"arguments":args}));
        let text = v["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap_or_else(|_| panic!("{name}: {text}"))
    }
}
#[test]
fn public_wire_contract() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::start(root, "codex");
    let tools = c.rpc("tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 19);
    assert!(tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "wait_for"));
    let r = c.tool(
        "context_pack",
        json!({"agent_id":"one","cwd":root,"scope":"systems","query":"apply_snapshot"}),
    );
    assert_eq!(r["coverage"]["returned"], 3, "{r}");
    let p=c.tool("execute_pipeline",json!({"agent_id":"two","cwd":root,"steps":[{"id":"a","tool":"search_files","args":{"patterns":["apply_snapshot"],"base":"game/systems"}},{"id":"b","tool":"read_files","from_hits":"a","radius":1}]}));
    assert!(p["ok"] == true, "{p}");
    let item = json!({"tool":"inspect_files","args":{"dirs":["game/systems"]}});
    let batch = c.tool(
        "parallel_batch",
        json!({"agent_id":"three","cwd":root,"items":[item,item]}),
    );
    assert_eq!(batch["results"][1]["duplicate_of"], 0, "{batch}");
    let s = c.tool("session_stats", json!({}));
    assert!(
        s["estimated_mcp_requests_saved"].as_u64().unwrap() >= 2,
        "{s}"
    );
    let plan=c.tool("plan_tasks",json!({"cwd":root,"workers":2,"tasks":[{"id":"a","files":["test.rs"]},{"id":"b","files":["check.rs"],"depends_on":["a"]}]}));
    assert_eq!(plan["ready"], json!(["a"]), "{plan}");
    let change = c.tool(
        "change_impact",
        json!({"cwd":root,"paths":["game/systems/a.gd"],"available":["tests/test_a.gd"]}),
    );
    assert!(change["impact"]["uncertain"] == true, "{change}");
}
#[test]
fn handoff_rejects_stale_revision_and_evidence() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::start(root, "codex");
    let mut d = Client::start(root, "claude");
    let a=c.tool("task_state",json!({"cwd":root,"action":"define","revision":0,"task_id":"sample","requirements":[{"id":"a","title":"Review input"}]}));
    assert_eq!(a["ready"], false, "{a}");
    let args = json!({"cwd":root,"task_id":"sample","action":"record","status":"passed","id":"a","evidence":"specific case checked","paths":["game/systems/a.gd"],"revision":a["revision"]});
    let b = d.tool("task_state", args.clone());
    assert_eq!(b["ready"], true, "{b}");
    assert_eq!(c.tool("task_state", args)["ok"], false);
    fs::write(root.join("game/systems/a.gd"), "extends Node\n").unwrap();
    let r = c.tool(
        "task_state",
        json!({"cwd":root,"task_id":"sample","action":"get"}),
    );
    assert_eq!(r["ready"], false, "{r}");
    assert_eq!(r["stale_ids"], json!(["a"]));
}

#[test]
fn admitted_once_and_searchable_after_promotion() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::start(root, "claude");
    let run = c.tool(
        "run_short",
        json!({"cwd":root,"shell":"powershell","timeout_ms":100,
        "command":"Start-Sleep -Milliseconds 250; Add-Content once.txt done; 'H' + ('x' * 20000) + 'THE_END'"}),
    );
    assert_eq!(run["promoted"], true, "{run}");
    let key = &run["job_id"];
    let end = c.tool("job", json!({"job_id":key,"wait_ms":30000}));
    assert_eq!(end["exit_code"], 0, "{end}");
    assert!(end["stdout"].as_str().unwrap().contains("THE_END"));
    assert_eq!(end["truncated"], true);
    let log = c.tool(
        "job",
        json!({"job_id":key,"action":"log","search":"THE_END"}),
    );
    assert_eq!(log["matched"], true, "{log}");
    assert_eq!(
        fs::read_to_string(root.join("once.txt")).unwrap().trim(),
        "done"
    );
    let collected = c.tool("collect_jobs", json!({"job_ids":[key],"wait_ms":0}));
    assert_eq!(collected["ok"], true, "{collected}");
    assert_eq!(collected["verified"], false);
}

#[test]
fn queue_cancellation_and_compact_wait() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::start(root, "--compact");
    assert_eq!(
        c.rpc("tools/list", json!({}))["tools"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    let mut ids = Vec::new();
    for n in 0..3 {
        let run = c.tool(
            "run",
            json!({"op":"start_long","cwd":root,"shell":"powershell",
              "command":format!("Start-Sleep -Seconds 3; Write-Output {n}")}),
        );
        if n == 2 {
            assert_eq!(run["queued"], true, "{run}");
        }
        ids.push(run["job_id"].as_str().unwrap().to_owned());
    }
    for id in ids.iter().rev() {
        let cancel = c.tool("wait", json!({"op":"job","action":"cancel","job_id":id}));
        assert_eq!(cancel["cancelled"], true, "{cancel}");
    }
    let ready = c.tool(
        "wait",
        json!({"op":"wait_for","cwd":root,"file":"game/systems/a.gd","wait_ms":0}),
    );
    assert_eq!(ready["matched"], true, "{ready}");
}

#[test]
fn reconnect_is_scoped_to_the_same_broker_session() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    let connect = |session: &str| {
        Client::launch(
            root,
            Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
                .args(["--broker-client", "codex"])
                .env("PWSH_POOL_BROKER_SESSION", session),
        )
    };
    let start = connect(&first).tool(
        "start_long",
        json!({"cwd":root,"command":"Write-Output reconnected","shell":"powershell"}),
    );
    let id = start["job_id"].as_str().unwrap();
    let other = connect(&second).tool("job", json!({"job_id":id}));
    let resumed = connect(&first).tool("job", json!({"job_id":id,"wait_ms":30000}));
    for key in [&first, &second] {
        let output = Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
            .args(["--broker-close", "codex"])
            .env("PWSH_POOL_BROKER_SESSION", key)
            .env("PWSH_POOL_PROJECT_ROOT", root)
            .env("LOCALAPPDATA", root.join("local"))
            .env_remove("PWSH_POOL_SERENA")
            .env_remove("PWSH_POOL_GRAPHIFY")
            .env_remove("PWSH_POOL_GRAPH_PATH")
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("closed"));
    }
    assert_eq!(other["exit_code"], -1);
    assert_eq!(resumed["exit_code"], 0, "{resumed}");
    assert!(resumed["stdout"].as_str().unwrap().contains("reconnected"));
}
