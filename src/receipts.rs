//! Local completion receipts. Never persist command text, logs, cwd or environment.
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn key(id: &str) -> Option<Vec<u8>> {
    let raw = id.strip_prefix("wait-").unwrap_or(id);
    (raw.len() == 32 && raw.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Sha256::digest(id.as_bytes()).to_vec())
}

fn io(id: &str, body: Option<Value>) -> Option<Value> {
    let hash = key(id)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let root = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    if !root.is_absolute() {
        return None;
    }
    let path = root.join("pwsh-pool/receipts-v12.sqlite3");
    let mut db = crate::ledger::open_database(&path, body.is_some()).ok()??;
    db.busy_timeout(Duration::from_millis(450)).ok()?;
    if let Some(value) = body {
        let tx = db.transaction().ok()?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS receipts (id BLOB PRIMARY KEY, expires INTEGER NOT NULL, data TEXT NOT NULL)").ok()?;
        tx.execute("DELETE FROM receipts WHERE expires<=?1 OR rowid IN (SELECT rowid FROM receipts ORDER BY rowid DESC LIMIT -1 OFFSET 2047)",[now]).ok()?;
        tx.execute(
            "INSERT OR REPLACE INTO receipts VALUES(?1,?2,?3)",
            params![hash, now + 86400, value.to_string()],
        )
        .ok()?;
        tx.commit().ok()?;
        return Some(Value::Null);
    }
    let s: String = db
        .query_row(
            "SELECT data FROM receipts WHERE id=?1 AND expires>?2 AND length(data)<=4096",
            params![hash, now],
            |r| r.get(0),
        )
        .optional()
        .ok()??;
    serde_json::from_str(&s).ok()
}

pub fn save_job(id: &str, code: i32, flag: &str, cut: bool) -> bool {
    io(id,Some(json!({"exit_code":code,"cancelled":flag=="cancel","timed_out":flag=="timeout","original_truncated":cut}))).is_some()
}

pub fn save_wait(id: &str, a: &Value) -> bool {
    let ids = if let Some(j) = a["job_id"].as_str() {
        vec![j]
    } else {
        a["job_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    if ids.is_empty() || ids.iter().any(|j| j.len() != 32 || key(j).is_none()) {
        return false;
    }
    io(id, Some(json!(ids))).is_some()
}

pub fn recover(id: &str) -> Option<Value> {
    let row = io(id, None)?;
    let mut summary = json!({"job_id":id,"recovered":true,"verified":false,"truncated":true,"status":"partial",
        "next":"仅恢复退出状态，不含输出。核对原日志与产物，不自动重交或记为通过。"});
    if id.starts_with("wait-") {
        let mut jobs = Vec::new();
        for v in row.as_array()?.iter().take(32) {
            let j = v.as_str()?;
            if j.len() != 32 || key(j).is_none() {
                return None;
            }
            jobs.push(
                recover(j)
                    .unwrap_or_else(|| json!({"job_id":j,"status":"unknown","verified":false})),
            );
        }
        summary["jobs"] = json!(jobs);
    } else {
        summary["running"] = json!(false);
        summary["exit_code"] = json!(row["exit_code"].as_i64()?);
        for k in ["cancelled", "timed_out", "original_truncated"] {
            summary[k] = json!(row[k].as_bool()?);
        }
        if summary["exit_code"] != 0 || summary["cancelled"] == true || summary["timed_out"] == true
        {
            summary["status"] = json!("failed");
        }
    }
    Some(summary)
}
