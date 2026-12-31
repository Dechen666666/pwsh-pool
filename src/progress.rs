//! Emit a single transition per batch. Never retain logs or mark gameplay accepted.
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};
static LAST: LazyLock<Mutex<HashMap<String, Value>>> = LazyLock::new(Default::default);

pub fn signals(s: &str) -> Value {
    let mut tags = BTreeSet::new();
    let mut legs = 0;
    let mut captured = 0;
    let mut escaped = 0;
    for line in s.lines() {
        if line.contains("SCRIPT ERROR")
            || line.contains("Parse Error")
            || line.contains("Compile Error")
        {
            tags.insert("script_error");
        }
        if line.contains("AssertionError")
            || line.contains("assertion failed")
            || line.starts_with("FAILED ")
        {
            tags.insert("assertion_failed");
        }
        if !line.starts_with("VOYAGE_RUN ") {
            continue;
        }
        if line.contains(" 段 ") && line.contains("过关") {
            legs += 1;
        }
        if line.contains(" tamed ") {
            captured += 1;
        }
        if line.contains(" escaped ") || line.contains("逃走") || line.contains(" fled ") {
            escaped += 1;
        }
        if line.contains("回到家") {
            tags.insert("home");
        }
        if line.contains("卡死") || line.contains("超时") {
            tags.insert("stalled");
        }
    }
    if legs + captured + escaped == 0 && tags.is_empty() {
        return Value::Null;
    }
    json!({"tags":tags,"leg_pass_lines":legs,"capture_lines":captured,"escape_lines":escaped,
        "next":if escaped>0 {"有逃走记录。核对对应关卡收服目标，回家和流程完成不能代替严格验收。"}else{"仅为可见日志线索，核对必验目标和退出状态。"}})
}

#[path = "diagnose.rs"]
mod diagnose;

pub fn observe(name: &str, args: &Value, b: &mut Value) {
    if !matches!(
        name,
        "job" | "collect_jobs" | "run_batch" | "run_short" | "start_long"
    ) || b["action"] == "log"
    {
        return;
    }
    diagnose::observe(name, args, b);
    let items = match name {
        "collect_jobs" => b["jobs"].as_array(),
        "run_batch" => b["results"].as_array(),
        _ => None,
    };
    let mut events = Vec::new();
    let mut any = false;
    for r in items.map_or_else(|| std::slice::from_ref(&*b), Vec::as_slice) {
        let id = r["job_id"].as_str();
        let diagnosis = signals(&format!(
            "{}\n{}",
            r["stdout"].as_str().unwrap_or(""),
            r["stderr"].as_str().unwrap_or("")
        ));
        if diagnosis.is_null() && id.is_none() {
            continue;
        }
        let status = if r["timed_out"] == true
            || r["cancelled"] == true
            || r["exit_code"].as_i64().is_some_and(|n| n != 0)
            || r["status"] == "failed"
        {
            "failed"
        } else if r["running"] == true {
            if r["queued"] == true {
                "queued"
            } else {
                "running"
            }
        } else if r["truncated"] == true || r["exit_code"] != 0 {
            "review"
        } else {
            "finished"
        };
        let mut event = json!({"phase":status});
        if !diagnosis.is_null() {
            event["diagnosis"] = diagnosis;
        }
        any = true;
        if let Some(j) = id {
            event["job_id"] = json!(j);
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if last.get(j) == Some(&event) {
                continue;
            }
            if last.len() >= 256 {
                last.clear()
            }
            last.insert(j.to_owned(), event.clone());
        }
        events.push(event);
    }
    if any {
        events.sort_by_key(|e| e["phase"] != "failed");
        b["progress"] = json!({"changed":!events.is_empty(),"events":events,
            "next":"只汇报新失败、重要里程碑或最终结果。无变化不重复播报，不追加轮询。"});
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn events_do_not_mask_failed_goals() {
        let mut b = json!({"job_id":"demo","stdout":"VOYAGE_RUN tuolong 75 escaped \nVOYAGE_RUN 通过 1 段，回到家","running":true});
        observe("job", &Value::Null, &mut b);
        assert_eq!(b["progress"]["events"][0]["diagnosis"]["escape_lines"], 1);
        observe("job", &Value::Null, &mut b);
        assert_eq!(b["progress"]["changed"], false);
        b["exit_code"] = json!(9);
        b["running"] = json!(false);
        observe("job", &Value::Null, &mut b);
        assert_eq!(b["progress"]["events"][0]["phase"], "failed");
    }
}
