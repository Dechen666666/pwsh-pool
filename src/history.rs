//! Hook telemetry is advisory and scoped to the session + launch directory.
//! Never persist hook payloads, user paths, commands, raw IDs or error messages.
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, time::Duration};

// Only integer indices from this closed vocabulary are stored.
const RULES: &[(&str, &str)] = &[
    ("PERMISSION_DENIED", "真实权限拒绝时停止，不换通道"),
    (
        "ROUTE_REQUIRED",
        "项目源码含 Markdown 走 read，查找走 search_files",
    ),
    (
        "UNSUPPORTED_FILE",
        "先预检文件类型，不支持的文件别混入源码编辑",
    ),
    ("PROTECTED_CONFIG", "受保护配置停止修改，不重试或绕行"),
    ("MIXED_EOL", "混合换行文件单独处理，保留其他改动"),
    ("READ_BUDGET", "缩小读取范围，只补关键证据"),
    ("STALE_VERSION", "只刷新变化文件的快照"),
    ("INVALID_ARGUMENT", "先核对参数格式"),
    ("REPEATED_FAILURE", "条件未变不要重试"),
    ("VERIFICATION_REQUIRED", "补足未验证条件"),
    ("BATCH_FAILURE", "检查分项，勿重交整批"),
    ("REAL_FAILURE", "定位最早实际错误，输入变化后再复验"),
    ("IDLE_WAIT", "空等改用 wait 查询原任务或明确条件"),
    ("OTHER", "查看具体原因，保留原有权限限制"),
];

fn bit(code: &str) -> i64 {
    let idx = RULES
        .iter()
        .position(|r| r.0 == code)
        .unwrap_or(RULES.len() - 1);
    1 << idx
}

fn scope(msg: &Value) -> Option<Vec<u8>> {
    let id = msg["session_id"].as_str()?.trim();
    let cwd = msg["cwd"].as_str()?.trim_end_matches(['\\', '/']);
    if id.is_empty() || id.len() > 512 || cwd.is_empty() || cwd.len() > 4096 {
        return None;
    }
    let path = cwd.replace('/', "\\").to_lowercase();
    Some(Sha256::digest(json!([id, path]).to_string()).to_vec())
}

fn database(create: bool) -> Option<Connection> {
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    if !root.is_absolute() {
        return None;
    }
    let path = root.join("pwsh-pool/history-v14.sqlite3");
    let db = crate::ledger::open_database(&path, create).ok()??;
    db.busy_timeout(Duration::from_millis(100)).ok()?;
    if create {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS events(
          owner BLOB NOT NULL, eid BLOB NOT NULL, signature BLOB,
          kind INTEGER NOT NULL, flags INTEGER NOT NULL, avoided INTEGER NOT NULL,
          expires INTEGER NOT NULL, PRIMARY KEY(owner,eid));",
        )
        .ok()?;
    }
    Some(db)
}

#[repr(usize)]
#[derive(Clone, Copy)]
enum Kind {
    Success,
    Failed,
    Blocked,
    Pending,
    Partial,
    Preflight,
}
const KINDS: [&str; 6] = [
    "success",
    "failed",
    "blocked",
    "pending",
    "partial",
    "preflight",
];

fn write(msg: &Value, kind: Kind, flags: i64, avoided: usize, job: Option<&str>) -> Option<()> {
    let owner = scope(msg)?;
    let name = msg["tool_name"].as_str()?;
    let args = &msg["tool_input"];
    let mut sig = Sha256::new();
    sig.update(&owner);
    sig.update(name.as_bytes());
    serde_json::to_writer(&mut sig, args).ok()?;
    let signature = sig.finalize().to_vec();
    let mut hash = Sha256::new();
    if let Some(id) = msg["tool_use_id"]
        .as_str()
        .or_else(|| msg["call_id"].as_str())
        .filter(|s| !s.is_empty())
    {
        hash.update(json!([msg["agent_id"], id]).to_string().as_bytes());
    } else if let Some(j) = job {
        // Fall back to a terminal job ID only if the client omits call IDs.
        hash.update(b"job:");
        hash.update(j.as_bytes());
    } else {
        // No reliable event ID: preserve separate calls, still count equal inputs.
        hash.update(uuid::Uuid::new_v4().as_bytes());
    }
    let event = hash.finalize().to_vec();
    let mut db = database(true)?;
    let tx = db.transaction().ok()?;
    tx.execute(
        "INSERT OR IGNORE INTO events VALUES(?1,?2,?3,?4,?5,?6,unixepoch()+14400)",
        params![owner, event, signature, kind as i64, flags, avoided as i64],
    )
    .ok()?;
    tx.execute(
        "DELETE FROM events WHERE expires<=unixepoch() OR rowid IN
        (SELECT rowid FROM events ORDER BY rowid DESC LIMIT -1 OFFSET 4096)",
        [],
    )
    .ok()?;
    tx.commit().ok()
}

pub fn denied(msg: &Value, code: &str) {
    if msg["hook_event_name"] == "PreToolUse" {
        let _ = write(msg, Kind::Blocked, bit(code), 0, None);
    }
}

// Unwrap only protocol containers; don't inspect stdout or text in user files.
fn unwrap_body(v: &Value, depth: u8) -> Option<Value> {
    if depth > 6 {
        return None;
    }
    match v {
        Value::String(s) => unwrap_body(&serde_json::from_str(s).ok()?, depth + 1),
        Value::Array(a) => unwrap_body(a.first()?, depth + 1),
        Value::Object(_)
            if [
                "ok",
                "running",
                "exit_code",
                "diagnosis",
                "executed",
                "files",
                "jobs",
                "results",
                "verified",
                "status",
                "error",
                "matched",
                "truncated",
                "elapsed_ms",
            ]
            .iter()
            .any(|k| v.get(*k).is_some()) =>
        {
            Some(v.clone())
        }
        Value::Object(_) => [
            "structuredContent",
            "structured_content",
            "content",
            "text",
            "result",
        ]
        .iter()
        .find_map(|k| unwrap_body(&v[*k], depth + 1)),
        _ => None,
    }
}

fn classify(body: &Value, err: bool) -> (Kind, i64) {
    let code = body["diagnosis"]["code"].as_str().unwrap_or_default();
    let status = body["status"].as_str().unwrap_or_default();
    if status == "blocked"
        || body["executed"] == false
        || body["guidance"]["status"] == "blocked"
        || matches!(
            code,
            "PERMISSION_DENIED"
                | "ROUTE_REQUIRED"
                | "UNSUPPORTED_FILE"
                | "PROTECTED_CONFIG"
                | "MIXED_EOL"
                | "READ_BUDGET"
                | "STALE_VERSION"
                | "INVALID_ARGUMENT"
                | "VERIFICATION_REQUIRED"
        )
    {
        return (Kind::Blocked, bit(code));
    }
    if err
        || body["ok"] == false
        || body["exit_code"].as_i64().is_some_and(|i| i != 0)
        || !body["error"].is_null()
        || status == "failed"
        || matches!(code, "REAL_FAILURE" | "BATCH_FAILURE" | "REPEATED_FAILURE")
    {
        return (
            Kind::Failed,
            bit(if code.is_empty() {
                "REAL_FAILURE"
            } else {
                code
            }),
        );
    }
    if body["running"] == true || status == "running" || body["queued"] == true {
        return (Kind::Pending, 0);
    }
    if body.is_null()
        || body["verified"] == false
        || body["truncated"] == true
        || body["timed_out"] == true
        || body["recovered"] == true
        || matches!(status, "unknown" | "partial")
    {
        return (Kind::Partial, 0);
    }
    (Kind::Success, 0)
}

pub fn post(msg: &Value) {
    let failure = msg["hook_event_name"] == "PostToolUseFailure";
    if msg["hook_event_name"] != "PostToolUse" && !failure {
        return;
    }
    let Some(name) = msg["tool_name"]
        .as_str()
        .and_then(|n| n.strip_prefix("mcp__pwsh_pool__"))
    else {
        return;
    };
    if !matches!(
        name,
        "read" | "run" | "edit" | "wait" | "task" | "plan" | "graph" | "stats"
    ) {
        return;
    }
    let response = &msg["tool_response"];
    let body = unwrap_body(response, 0).unwrap_or(Value::Null);
    let err = failure || response["isError"] == true || response["is_error"] == true;
    let (mut kind, mut flags) = classify(&body, err);
    let arg = &msg["tool_input"];
    let mut avoided = 0;
    if name == "read"
        && arg["op"] == "check_call"
        && !err
        && body["ok"] == true
        && body["valid"].is_boolean()
    {
        kind = Kind::Preflight;
        avoided = usize::from(body["valid"] == false);
        if avoided == 0 {
            flags = 0;
        }
    }
    if name == "edit"
        && arg["op"] == "preflight"
        && body["ok"] == true
        && body["files"].is_array()
        && matches!(kind, Kind::Success)
    {
        kind = Kind::Preflight;
        for f in body["files"].as_array().into_iter().flatten().take(128) {
            if f["editable"] == false {
                flags |= bit(f["code"].as_str().unwrap_or_default());
                avoided += 1;
            }
        }
    }
    let job = if matches!(name, "run" | "wait")
        && body["running"] == false
        && !body["exit_code"].is_null()
        && arg["action"] != "log"
        && body["recovered"] != true
    {
        body["job_id"].as_str().filter(|s| !s.is_empty())
    } else {
        None
    };
    let _ = write(msg, kind, flags, avoided, job);
}

fn summary(msg: &Value) -> Option<Value> {
    let owner = scope(msg)?;
    let mut counts = [0i64; 6];
    let mut codes = [0i64; RULES.len()];
    let mut avoided = 0i64;
    let mut repeated = 0i64;
    let mut total = 0i64;
    if let Some(db) = database(false) {
        let mut query = db
            .prepare(
                "SELECT kind,flags,avoided,signature FROM events
            WHERE owner=?1 AND expires>unixepoch() ORDER BY rowid DESC LIMIT 4096",
            )
            .ok()?;
        let mut rows = query.query([owner]).ok()?;
        let mut seen = std::collections::HashSet::<Vec<u8>>::new();
        while let Some(row) = rows.next().ok()? {
            let kind: usize = row.get(0).ok()?;
            let flags: i64 = row.get(1).ok()?;
            let skips: i64 = row.get(2).ok()?;
            let signature: Vec<u8> = row.get(3).ok()?;
            if signature.len() != 32 || !(0..=128).contains(&skips) {
                return None;
            }
            if !seen.insert(signature) {
                repeated += 1
            }
            *counts.get_mut(kind)? += 1;
            total += 1;
            avoided += skips;
            for (i, count) in codes.iter_mut().enumerate() {
                if flags & (1 << i) != 0 {
                    *count += 1
                }
            }
        }
    }
    let rate = |value: i64| value as f64 / total.max(1) as f64;
    let mut out = json!({"ok":true,"total":total,"avoided":avoided,"repeated":repeated,
        "failure_rate":rate(counts[Kind::Failed as usize]),"blocked_rate":rate(counts[Kind::Blocked as usize]),
        "repeat_rate":rate(repeated),"codes":{},"ttl_seconds":14400,"capacity":4096});
    for (i, key) in KINDS.iter().enumerate() {
        out[*key] = json!(counts[i]);
    }
    for (i, (key, _)) in RULES.iter().enumerate() {
        if codes[i] != 0 {
            out["codes"][*key] = json!(codes[i]);
        }
    }
    Some(out)
}

pub fn report(msg: &Value) -> Value {
    summary(msg).unwrap_or_else(
        || json!({"ok":false,"error":"Missing scope or unavailable session history"}),
    )
}

pub fn recap(msg: &Value) -> String {
    let Some(out) = summary(msg) else {
        return String::new();
    };
    let mut rules: Vec<_> = RULES
        .iter()
        .filter_map(|(code, tip)| {
            let count = out["codes"][*code].as_u64()?;
            Some((count, *code, *tip))
        })
        .collect();
    rules.sort_by_key(|(n, _, _)| std::cmp::Reverse(*n));
    if rules.is_empty() {
        return String::new();
    }
    let snippets = rules
        .iter()
        .take(4)
        .map(|(_, code, tip)| format!("{code} {tip}"))
        .collect::<Vec<_>>()
        .join("；");
    format!(" 本会话已遇到的边界（含预检提示）{snippets}。已有结果先复用，变化后按需复验。")
}
