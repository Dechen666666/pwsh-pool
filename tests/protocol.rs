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
        let mut child = Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
            .arg(role)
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
    assert_eq!(tools["tools"].as_array().unwrap().len(), 18);
    let r = c.tool(
        "context_pack",
        json!({"cwd":root,"scope":"systems","query":"apply_snapshot"}),
    );
    assert_eq!(r["coverage"]["returned"], 3, "{r}");
    let p=c.tool("execute_pipeline",json!({"cwd":root,"steps":[{"id":"a","tool":"search_files","args":{"patterns":["apply_snapshot"],"base":"game/systems"}},{"id":"b","tool":"read_files","from_hits":"a","radius":1}]}));
    assert!(p["ok"] == true, "{p}");
    let item = json!({"tool":"inspect_files","args":{"dirs":["game/systems"]}});
    let batch = c.tool("parallel_batch", json!({"cwd":root,"items":[item,item]}));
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
