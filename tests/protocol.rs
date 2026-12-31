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
    fn raw_rpc(&mut self, method: &str, params: Value) -> Value {
        self.seq += 1;
        let msg = json!({"jsonrpc":"2.0","method":method,"params":params,"id":self.seq});
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
        let mut row = String::new();
        self.reader.read_line(&mut row).unwrap();
        let v: Value = serde_json::from_str(&row).unwrap();
        assert_eq!(v["id"], self.seq);
        v
    }
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let v = self.raw_rpc(method, params);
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
    assert_eq!(tools["tools"].as_array().unwrap().len(), 21);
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
fn resident_preflight_and_idle_checks_are_independent() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::launch(
        root,
        Command::new(env!("CARGO_BIN_EXE_pwsh-pool")).args(["--compact", "--claude-preflight"]),
    );
    let tools = c.rpc("tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 9);
    let batch = json!({"op":"run_batch","cwd":root,"commands":[
        {"command":"Set-Content unexpected.txt oops"},
        {"command":"Start-Sleep -Seconds 5"}
    ]});
    let event = json!({"tool_name":"mcp__pwsh_pool__run","hook_event_name":"PreToolUse",
        "cwd":root,"tool_input":batch.to_string()});
    for args in [event, json!({})] {
        let response = c.rpc("tools/call", json!({"name":"preflight","arguments":args}));
        assert_eq!(response["isError"], false);
        assert_eq!(response["content"].as_array().unwrap().len(), 1);
        let decision: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
    }
    let result = c.tool("run", batch);
    assert!(result["error"].as_str().unwrap().contains("wait_for"));
    assert!(!root.join("unexpected.txt").exists());
    let event = json!({"tool_name":"mcp__pwsh_pool__read","hook_event_name":"PreToolUse",
        "cwd":root,"agent_id":"worker-a","tool_input":{"op":"search_files","patterns":["abc"],"cwd":root}});
    let decision = c.tool("preflight", event);
    assert_eq!(
        decision["hookSpecificOutput"]["updatedInput"]["agent_id"],
        "worker-a"
    );
}

#[test]
fn compact_batch_preflights_every_command_and_preserves_order() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::start(root, "--compact");
    let rejected = c.rpc(
        "tools/call",
        json!({"name":"run","arguments":{"op":"run_batch","cwd":root,"commands":[
            {"command":"Set-Content unexpected.txt oops","shell":"powershell"},
            {"command":"echo do-not-echo","timeout_ms":"private-input"}
        ]}}),
    );
    assert_eq!(rejected["isError"], true, "{rejected}");
    let diagnostic = rejected["content"][0]["text"].as_str().unwrap();
    assert!(
        diagnostic.contains("commands[1].timeout_ms"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("private-input"));
    assert!(!root.join("unexpected.txt").exists());

    // The first command can finish only if a later command runs in parallel.
    let rendezvous = concat!(
        "$end = [DateTime]::UtcNow.AddSeconds(6); ",
        "while (-not (Test-Path ready.txt)) { ",
        "if ([DateTime]::UtcNow -gt $end) { throw 'serial execution' }; ",
        "Start-Sleep -Milliseconds 25 }; Write-Output first"
    );
    let batch = c.tool(
        "run",
        json!({"op":"run_batch","cwd":root,"commands":[
            {"command":rendezvous,"shell":"powershell","timeout_ms":10000},
            {"command":"Set-Content ready.txt ok; Write-Output second","shell":"powershell","timeout_ms":10000}
        ]}),
    );
    assert_eq!(batch["ok"], true, "{batch}");
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for (result, expected) in results.iter().zip(["first", "second"]) {
        assert_eq!(result["exit_code"], 0, "{result}");
        assert_eq!(result["stdout"].as_str().unwrap().trim(), expected);
    }
    assert!(!root.join("unexpected.txt").exists());
}

#[test]
fn read_versions_edit_only_the_observed_revision() {
    let dir = Sandbox::new();
    let root = dir.0.join("repo");
    fs::create_dir(&root).unwrap();
    let config = dir.0.join("policy.json");
    fs::write(
        &config,
        json!({"roots":[dir.0],"deny_files":["locked.gd"]}).to_string(),
    )
    .unwrap();
    let git = Command::new("git")
        .current_dir(&root)
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(git.status.success(), "{:?}", git.stderr);
    let mut c = Client::launch(
        &root,
        Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
            .arg("--compact")
            .env("PWSH_POOL_POLICY_FILE", config),
    );
    for (op, path) in [("read_files", "one.gd"), ("inspect_files", "two.gd")] {
        let file = root.join(path);
        fs::write(&file, "first\nsecond\n").unwrap();
        let read = json!({"op":op,"cwd":root,"files":[{"path":path,"start":1,"end":1}]});
        let edit = |version: &Value| {
            json!({"op":"batch_edit","cwd":root,"version":version,
                "edits":[{"path":path,"old":"first","new":"changed"}]})
        };
        let before = c.tool("read", read.clone());
        assert!(before["version"].is_string(), "{before}");
        assert_eq!(before["files"][0]["text"].as_str().unwrap().trim(), "first");
        // A change outside the returned slice still invalidates the whole file.
        fs::write(&file, "first\nSECOND\n").unwrap();
        let stale = c.tool("edit", edit(&before["version"]));
        assert_eq!(stale["ok"], false, "{stale}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "first\nSECOND\n");
        let mut refresh = read;
        refresh["focus_reason"] = json!("Retry after external change");
        let fresh = c.tool("read", refresh);
        assert!(fresh["version"].is_string(), "{fresh}");
        let done = c.tool("edit", edit(&fresh["version"]));
        assert_eq!(done["verified"], true, "{done}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed\nSECOND\n");
    }
    fs::write(root.join("locked.gd"), "read only").unwrap();
    let locked = c.tool(
        "read",
        json!({"op":"read_files","cwd":root,"files":[{"path":"locked.gd"}]}),
    );
    assert_eq!(locked["files"][0]["text"], "read only");
    assert!(locked.get("version").is_none(), "{locked}");
}

#[test]
fn v11_runner_is_not_its_own_test() {
    let dir = Sandbox::new();
    let root = dir.0.join("repo");
    let path = "game/tests/visual/voyage_runner.gd";
    let target = "game/tests/unit/test_voyage_runner.gd";
    fs::create_dir_all(root.join("game/tests/visual")).unwrap();
    fs::create_dir_all(root.join("game/tests/unit")).unwrap();
    fs::write(root.join(path), "first\nsecond\n").unwrap();
    fs::write(root.join(target), "test\n").unwrap();
    let config = dir.0.join("policy.json");
    fs::write(&config, json!({"roots":[dir.0]}).to_string()).unwrap();
    assert!(Command::new("git")
        .current_dir(&root)
        .args(["init", "-q"])
        .output()
        .unwrap()
        .status
        .success());
    let mut c = Client::launch(
        &root,
        Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
            .arg("--compact")
            .env("PWSH_POOL_POLICY_FILE", config),
    );
    let snap = c.tool(
        "edit",
        json!({"op":"edit_snapshot","cwd":root,"files":[
            {"path":path,"start":1,"end":1},{"path":path,"start":2,"end":2}]}),
    );
    assert!(snap["version"].is_string(), "{snap}");
    let edit = c.tool(
        "edit",
        json!({"op":"batch_edit","cwd":root,"version":snap["version"],
            "edits":[{"path":path,"old":"second","new":"changed"}]}),
    );
    assert_eq!(edit["verified"], true, "{edit}");
    assert_eq!(edit["verification"]["tests"], json!([target]), "{edit}");
    assert_eq!(edit["verification"]["missing"], json!([path]), "{edit}");
    let work = c.tool(
        "run",
        json!({"op":"start_long","cwd":root,"command":"Write-Output 'voyage_run.ps1'"}),
    );
    assert_eq!(work["running"], true, "{work}");
    assert_eq!(
        work["verification"]["background_work"]["uncovered"],
        json!([path]),
        "{work}"
    );
    let done = c.tool(
        "wait",
        json!({"op":"job","job_id":work["job_id"],"wait_ms":600000,"max_chars":4096}),
    );
    assert_eq!(done["exit_code"], 0, "{done}");
    assert_eq!(done["verification"]["status"], "review", "{done}");
    assert_eq!(done["verification"]["missing"], json!([path]));
}

#[test]
fn single_report_read_preserves_the_tail() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let report = format!("{}finished", "short row\n".repeat(2500));
    fs::write(root.join("report.txt"), &report).unwrap();
    let mut c = Client::start(root, "--compact");
    let read = c.tool(
        "read",
        json!({"op":"read_files","cwd":root,"files":[{"path":"report.txt"}]}),
    );
    assert_eq!(read["files"][0]["text"], report);
    assert_eq!(read["truncated"], false);
}

#[test]
fn queue_cancellation_and_compact_wait() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let config = root.join("policy.json");
    fs::write(&config, json!({"roots":[root],"local":2}).to_string()).unwrap();
    let mut c = Client::launch(
        root,
        Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
            .arg("--compact")
            .env("PWSH_POOL_POLICY_FILE", config),
    );
    let list = c.rpc("tools/list", json!({}));
    let tools = list["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 8);
    let wait = tools.iter().find(|t| t["name"] == "wait").unwrap();
    assert_eq!(wait["annotations"]["readOnlyHint"], true);
    let run = tools.iter().find(|t| t["name"] == "run").unwrap();
    assert_ne!(run["annotations"]["readOnlyHint"], true);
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
    let refused = c.raw_rpc(
        "tools/call",
        json!({"name":"wait","arguments":{"op":"job","action":"cancel","job_id":ids[2]}}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("cancel_job"));
    let live = c.tool("wait", json!({"op":"job","job_id":ids[2],"wait_ms":0}));
    assert_eq!(live["cancelled"], false, "{live}");
    assert_eq!(live["running"], true, "{live}");
    for id in ids.iter().rev() {
        let cancel = c.tool("run", json!({"op":"cancel_job","job_id":id}));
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
    let mut primary = connect(&first);
    for (id, name, arguments) in [
        (
            41,
            "wait_for",
            json!({"cwd":root,"file":"missing.txt","wait_ms":1000}),
        ),
        (
            42,
            "read_files",
            json!({"cwd":root,"files":[{"path":"game/systems/a.gd"}]}),
        ),
    ] {
        let msg = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        writeln!(primary.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
    }
    for id in [42, 41] {
        let mut line = String::new();
        primary.reader.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["isError"], false);
    }
    let start = primary.tool(
        "start_long",
        json!({"cwd":root,"command":"Write-Output reconnected","shell":"powershell"}),
    );
    drop(primary);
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

#[test]
fn file_freshness_timeout_and_delta_reads() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut c = Client::start(root, "--classic");
    let file = "game/systems/a.gd";
    let meta = fs::metadata(root.join(file)).unwrap();
    let ts = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let timeout=c.rpc("tools/call",json!({"name":"wait_for","arguments":{"cwd":root,"file":file,"newer_than_ms":ts,"wait_ms":10}}));
    assert_eq!(timeout["isError"], false, "{timeout}");
    let body: Value =
        serde_json::from_str(timeout["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["matched"], false);
    assert_eq!(body["timed_out"], true);
    let stable = c.tool(
        "wait_for",
        json!({"cwd":root,"file":file,"newer_than_ms":ts-1,"stable_ms":100,"wait_ms":2000}),
    );
    assert_eq!(stable["matched"], true);
    assert!(stable["elapsed_ms"].as_u64().unwrap() >= 100);
    let r = c.tool(
        "start_long",
        json!({"cwd":root,"shell":"bash","command":"echo first; echo second >&2"}),
    );
    let id = &r["job_id"];
    let done = c.tool("wait_for", json!({"job_id":id,"wait_ms":15000}));
    assert_eq!(done["exit_code"], 0, "{done}");
    assert!(done["stderr_tail"].as_str().unwrap().contains("second"));
    let a = c.tool("job", json!({"job_id":id,"cursor":{}}));
    let b = c.tool("job", json!({"job_id":id,"cursor":a["cursor"]}));
    assert_eq!(a["stdout"].as_str().unwrap().trim(), "first");
    assert_eq!(b["stdout"], "");
    assert_eq!(b["stderr"], "");
}

#[test]
fn configurable_edit_roots_and_git_line_endings() {
    let dir = Sandbox::new();
    let root = dir.0.join("repo");
    fs::create_dir(&root).unwrap();
    let config = dir.0.join("policy.json");
    fs::write(
        &config,
        json!({"roots":[dir.0],"deny_files":["locked.gd"]}).to_string(),
    )
    .unwrap();
    let prefs = dir.0.join("gitconfig");
    fs::write(&prefs, "[core]\n autocrlf = true\n").unwrap();
    let git = |a: &[&str]| {
        let o = Command::new("git")
            .current_dir(&root)
            .args(a)
            .env("GIT_CONFIG_GLOBAL", &prefs)
            .output()
            .unwrap();
        assert!(o.status.success(), "{:?}", o.stderr);
    };
    git(&["init", "-q"]);
    fs::write(root.join("示例.gd"), "one\r\ntwo\r\nthree\r\n").unwrap();
    git(&["add", "--", "示例.gd"]);
    fs::write(root.join("示例.gd"), "one\r\ntwo\r\nthree\r\nfour\r\n").unwrap();
    let mut c = Client::launch(
        &root,
        Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
            .arg("--classic")
            .env("PWSH_POOL_POLICY_FILE", &config)
            .env("GIT_CONFIG_GLOBAL", &prefs),
    );
    let diff = c.tool(
        "run_short",
        json!({"cwd":root,"command":"git diff --numstat"}),
    );
    assert_eq!(diff["mode"], "direct", "{diff}");
    assert_eq!(diff["stdout"].as_str().unwrap().trim(), "1\t0\t示例.gd");
    let rejected = c.tool(
        "edit_snapshot",
        json!({"cwd":root,"files":[{"path":"locked.gd"}]}),
    );
    assert_eq!(rejected["ok"], false);
    let snap = c.tool(
        "edit_snapshot",
        json!({"cwd":root,"files":[{"path":"key_light.gd"}]}),
    );
    assert_eq!(snap["ok"], true, "{snap}");
    let edited=c.tool("batch_edit",json!({"cwd":root,"version":snap["version"],"edits":[{"path":"key_light.gd","old":"","new":"extends Node\n"}]}));
    assert_eq!(edited["verified"], true, "{edited}");
}

#[test]
#[ignore = "latency gate: run alone on an idle Windows machine"]
fn foreground_latency_under_saturation() {
    let dir = Sandbox::new();
    let root = &dir.0;
    let mut clients = Vec::new();
    for _ in 0..3 {
        let mut c = Client::start(root, "--classic");
        let warm = c.tool(
            "run_short",
            json!({"cwd":root,"command":"pwd","shell":"powershell"}),
        );
        assert_eq!(warm["exit_code"], 0);
        clients.push(c);
    }
    let mut ids = Vec::new();
    for (i, c) in clients.iter_mut().take(2).enumerate() {
        for j in 0..2 {
            let r = c.tool(
                "start_long",
                json!({"cwd":root,"command":format!("sleep 40; echo {i}-{j}"),"shell":"bash"}),
            );
            ids.push((i, r["job_id"].clone()));
        }
    }
    for (i, id) in &ids {
        let status = clients[*i].tool("job", json!({"job_id":id,"wait_ms":100}));
        assert_eq!(status["queued"], false, "{status}");
        assert_eq!(status["running"], true, "{status}");
    }
    let mut timings = std::thread::scope(|scope| {
        let threads:Vec<_>=clients.iter_mut().map(|c|scope.spawn(move||{
            (0..30).map(|k|{
                let now=std::time::Instant::now();
                let v=c.tool("run_short",json!({"cwd":root,"command":if k%2==0{"pwd"}else{"Get-Location"},"shell":"powershell","timeout_ms":1000}));
                assert_eq!(v["exit_code"],0,"{v}");
                now.elapsed().as_micros()
            }).collect::<Vec<_>>()
        })).collect();
        threads
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for (i, id) in ids {
        assert_eq!(
            clients[i].tool("job", json!({"job_id":id,"action":"cancel"}))["cancelled"],
            true
        );
    }
    timings.sort_unstable();
    let p95 = timings[(timings.len() * 95).div_ceil(100) - 1];
    eprintln!("foreground n={} p95={p95}us", timings.len());
    assert!(p95 <= 300000, "foreground P95 exceeded 300 ms");
}

#[test]
fn engine_runner_locks_worktree_not_machine() {
    let a = Sandbox::new();
    let b = Sandbox::new();
    for d in [&a.0, &b.0] {
        fs::create_dir(d.join(".git")).unwrap();
        // Harmless stand-in for an engine runner. No Godot project is loaded.
        fs::write(d.join("run_tests.ps1"), "sleep 8\n").unwrap();
    }
    let mut x = Client::start(&a.0, "--classic");
    let mut y = Client::start(&b.0, "--classic");
    let launch = |client: &mut Client, dir: &Path, command: &str| {
        client.tool(
            "start_long",
            json!({"cwd":dir,"shell":"bash","command":command}),
        )["job_id"]
            .clone()
    };
    let first = launch(&mut x, &a.0, "bash ./run_tests.ps1");
    let status =
        |client: &mut Client, id: &Value| client.tool("job", json!({"job_id":id,"wait_ms":150}));
    assert_eq!(status(&mut x, &first)["queued"], false);
    let second = launch(&mut y, &a.0.join("game"), "bash ../run_tests.ps1");
    let other = launch(&mut y, &b.0, "bash ./run_tests.ps1");
    assert_eq!(status(&mut y, &second)["queued"], true);
    assert_eq!(status(&mut y, &other)["queued"], false);
    for (client, id) in [(&mut x, first), (&mut y, other)] {
        assert_eq!(
            client.tool("job", json!({"job_id":id,"action":"cancel"}))["cancelled"],
            true
        );
    }
    assert_eq!(status(&mut y, &second)["queued"], false);
    assert_eq!(
        y.tool("job", json!({"job_id":second,"action":"cancel"}))["cancelled"],
        true
    );
}
