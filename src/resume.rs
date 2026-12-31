//! Stop-time handoff. A hook can only reference live server-issued events.
//! No command, response text, or conversation is stored. No hook runs jobs.
use crate::bell::Bell;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::time::Duration;

fn hex_id(s: &str) -> bool {
    let v = s.strip_prefix("wait-").unwrap_or(s);
    v.len() == 32 && v.bytes().all(|x| x.is_ascii_hexdigit())
}

fn scope(msg: &Value) -> Option<Vec<u8>> {
    let session = msg["session_id"].as_str().filter(|s| !s.is_empty())?;
    let agent = msg["agent_id"].as_str().unwrap_or("");
    Some(Sha256::digest(json!([session, agent]).to_string()).to_vec())
}

fn database(create: bool) -> Option<Connection> {
    let root = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    if !root.is_absolute() {
        return None;
    }
    let db =
        crate::ledger::open_database(&root.join("pwsh-pool/resume-v13.sqlite3"), create).ok()??;
    db.busy_timeout(Duration::from_millis(500)).ok()?;
    if create {
        db.execute_batch("CREATE TABLE IF NOT EXISTS tickets(owner BLOB NOT NULL,id TEXT NOT NULL,expires INTEGER NOT NULL,PRIMARY KEY(owner,id));").ok()?;
    }
    Some(db)
}

fn response(v: &Value, level: u8) -> Option<Value> {
    if level > 6 {
        return None;
    }
    if v.is_object()
        && [
            "job_id",
            "wait_id",
            "jobs",
            "results",
            "running",
            "exit_code",
            "matched",
        ]
        .iter()
        .any(|k| v.get(k).is_some())
    {
        return Some(v.clone());
    }
    match v {
        Value::String(s) => response(&serde_json::from_str(s).ok()?, level + 1),
        Value::Array(a) => a.iter().take(4).find_map(|x| response(x, level + 1)),
        Value::Object(_) => [
            "text",
            "content",
            "result",
            "structuredContent",
            "structured_content",
        ]
        .iter()
        .find_map(|k| response(&v[*k], level + 1)),
        _ => None,
    }
}

fn record(msg: &Value, owner: &[u8]) -> Option<()> {
    let name = msg["tool_name"].as_str()?;
    if !matches!(name, "mcp__pwsh_pool__run" | "mcp__pwsh_pool__wait") {
        return None;
    }
    let arg = &msg["tool_input"];
    if arg["action"] == "log" {
        return None;
    }
    let out = response(&msg["tool_response"], 0)?;
    let mut rows = Vec::new();
    let mut capture = |row: &Value, fallback: &Value| {
        let running = row["running"] == true || row["status"] == "running";
        if !running
            && row["running"] != false
            && row["exit_code"].is_null()
            && !matches!(
                row["status"].as_str(),
                Some("completed" | "failed" | "passed" | "partial")
            )
        {
            return;
        }
        let chosen = row["wait_id"]
            .as_str()
            .or_else(|| row["job_id"].as_str())
            .or_else(|| fallback.as_str());
        if let Some(id) = chosen.filter(|s| hex_id(s)) {
            if !running || Bell::new(id, false).is_some() {
                rows.push((id.to_owned(), running))
            }
        }
    };
    if let Some(list) = out["results"].as_array().or_else(|| out["jobs"].as_array()) {
        for row in list.iter().take(32) {
            capture(row, &Value::Null)
        }
    } else {
        capture(&out, &arg["job_id"]);
    }
    // Migrate notifications to the watch atomically. Both asyncRewake and
    // Stop then contend on the same auto-reset event, never on two jobs.
    if out["background"] == true && !rows.is_empty() {
        for id in
            std::iter::once(&arg["job_id"]).chain(arg["job_ids"].as_array().into_iter().flatten())
        {
            if let Some(key) = id.as_str().filter(|s| hex_id(s) && !s.starts_with("wait-")) {
                rows.push((key.to_owned(), false));
            }
        }
    }
    if arg["job_id"]
        .as_str()
        .is_some_and(|s| s.starts_with("wait-") && hex_id(s))
        && out["background"] != true
    {
        rows.push((arg["job_id"].as_str()?.to_owned(), false));
    }
    if rows.is_empty() {
        return Some(());
    }
    let mut db = database(true)?;
    let tx = db.transaction().ok()?;
    tx.execute("DELETE FROM tickets WHERE expires < unixepoch() OR rowid IN (SELECT rowid FROM tickets ORDER BY rowid DESC LIMIT -1 OFFSET 2048)",[]).ok()?;
    for (id, pending) in rows {
        if pending {
            tx.execute(
                "INSERT OR IGNORE INTO tickets VALUES(?1,?2,unixepoch()+3900)",
                params![owner, id],
            )
            .ok()?;
        } else {
            tx.execute(
                "DELETE FROM tickets WHERE owner=?1 AND id=?2",
                params![owner, id],
            )
            .ok()?;
        }
    }
    tx.commit().ok()
}

fn stop(owner: &[u8], ms: u32) -> Option<Value> {
    let db = database(false)?;
    let mut stmt=db.prepare("SELECT id FROM tickets WHERE owner=?1 AND expires>=unixepoch() ORDER BY rowid DESC LIMIT 2048").ok()?;
    let ids = stmt
        .query_map([owner], |r| r.get::<_, String>(0))
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    drop(stmt);
    let live: Vec<_> = ids
        .iter()
        .filter(|id| hex_id(id))
        .filter_map(|id| {
            if let Some(b) = Bell::new(id, false) {
                return Some((id, b));
            }
            let _ = db.execute(
                "DELETE FROM tickets WHERE owner=?1 AND id=?2",
                params![owner, id],
            );
            None
        })
        .take(32)
        .collect();
    if live.is_empty() {
        return None;
    }
    let bells: Vec<_> = live.iter().map(|(_, b)| b).collect();
    let signalled = crate::bell::wait_any(&bells, ms);
    let mut ready = Vec::new();
    for (id, b) in &live {
        if !signalled || crate::bell::wait_any(&[b], 0) {
            let changed = db
                .execute(
                    "DELETE FROM tickets WHERE owner=?1 AND id=?2",
                    params![owner, id],
                )
                .ok()?;
            if changed == 1 && (!signalled || b.claim()) {
                ready.push(id.as_str())
            }
        }
    }
    if ready.is_empty() {
        return None;
    }
    let state = if signalled {
        "已有任务结束"
    } else {
        "仍有任务待核对"
    };
    Some(
        json!({"decision":"block","reason":format!("pwsh_pool {state}。仅在原请求仍需这些结果时，使用 wait op=job 核对原 ID {} 的输出和退出状态，按原授权继续未完成工作。不要重交命令，不把通知当作通过。用户已停止或任务有意常驻时无需继续。",ready.join(", "))}),
    )
}

pub fn hook() {
    let input = io::stdin().lock().take(4 * 1024 * 1024);
    let Ok(msg) = serde_json::from_reader::<_, Value>(input) else {
        println!("{{}}");
        return;
    };
    let mut answer = json!({});
    if let Some(owner) = scope(&msg) {
        match msg["hook_event_name"].as_str() {
            Some("PostToolUse" | "PostToolUseFailure") => {
                if msg["hook_event_name"] == "PostToolUse" {
                    let _ = record(&msg, &owner);
                }
                let _ = std::panic::catch_unwind(|| crate::history::post(&msg));
            }
            Some("Stop" | "SubagentStop") if msg["stop_hook_active"] != true => {
                if let Some(value) = stop(&owner, 50_000) {
                    answer = value
                }
            }
            _ => (),
        }
    }
    println!("{answer}");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinct_agents_and_no_untrusted_text() {
        let m = json!({"session_id":"s","agent_id":"a"});
        assert_ne!(scope(&m), scope(&json!({"session_id":"s","agent_id":"b"})));
        assert!(!hex_id("wait-not-an-id"));
        assert!(response(&json!({"stdout":"{\"job_id\":1}"}), 0).is_none());
        let inner = json!({"running":true,"job_id":"abc"});
        assert_eq!(
            response(
                &json!({"content":[{"type":"text","text":inner.to_string()}]}),
                0
            ),
            Some(inner)
        );
    }
}
