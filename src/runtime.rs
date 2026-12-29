//! One dispatch boundary for native and composite calls.
use crate::{graph, guard, metrics, recovery};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Instant;

type Reply = Result<Value, String>;
pub fn base(name: &str, a: &Value) -> Reply {
    crate::call(name, a)
}

fn validate(name: &str, a: &Value) -> Result<(), String> {
    let spec = crate::schema()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == name)
        .ok_or("Unknown primitive")?;
    let shape = &spec["inputSchema"];
    if !crate::valid(a, shape, shape) {
        return Err(format!("Invalid arguments for {name}"));
    }
    Ok(())
}
fn primitive(name: &str, a: &Value, internal: bool) -> Reply {
    if name == "get_symbols_overview" && internal {
        metrics::sent();
        return crate::bridge::symbols(name, a);
    }
    if internal {
        if !matches!(
            name,
            "graph_lookup"
                | "read_files"
                | "inspect_files"
                | "search_files"
                | "batch_edit"
                | "start_long"
                | "job"
        ) {
            return Err("Not a composite primitive".into());
        }
        if name == "job" && a.get("action").is_some_and(|v| v != "status") {
            return Err("Only job status is allowed in a composite call".into());
        }
        validate(name, a)?;
    }
    if name == "graph_lookup" {
        if internal {
            metrics::sent();
        }
        return graph::lookup(a, internal);
    }
    if let Err(why) = guard::before(name, a) {
        return Ok(json!({"ok":false,"executed":false,"focus":why}));
    }
    if internal {
        metrics::sent();
    }
    let mut result = base(name, a);
    guard::after(name, a, result.as_ref().unwrap_or(&Value::Null));
    if let Ok(v) = &mut result {
        guard::display(name, a, v);
        if name == "batch_edit" && v["verified"] == true {
            if let Some(cwd) = a["cwd"].as_str().map(std::path::Path::new) {
                if graph::uses_configured_game(cwd) {
                    crate::bridge::schedule();
                } else {
                    crate::auto_graph::changed(cwd);
                }
            }
        }
    }
    result
}

pub fn inner(name: &str, a: &Value) -> Reply {
    let start = Instant::now();
    let r = primitive(name, a, true);
    if let Ok(v) = &r {
        let info = recovery::classify(name, v);
        metrics::record(
            name,
            start,
            info["status"].as_str().unwrap_or("unknown"),
            v,
            true,
        );
    } else {
        metrics::record(name, start, "failed", &Value::Null, true);
    }
    r
}

fn dispatch(name: &str, a: &Value) -> Reply {
    match name {
        "context_pack" => crate::context::run(a),
        "parallel_batch" | "execute_pipeline" => crate::pipeline::run(name, a),
        "edit_and_check" | "collect_jobs" => crate::checks::run(name, a),
        "task_state" => {
            let mut result = crate::ledger::run(a)?;
            if std::env::args().skip(1).any(|arg| arg == "codex") {
                if let Some(name) = result["suggested_skill"].as_str() {
                    result["suggested_skill"] = json!(name.replace("mattpocock-skills:", "matt-"));
                }
            }
            Ok(result)
        }
        "change_impact" => {
            crate::bridge::schedule();
            crate::impact::run(a)
        }
        "session_stats" => Ok(metrics::snapshot()),
        "plan_tasks" => crate::schedule::run(a),
        _ => primitive(name, a, false),
    }
}

pub fn execute(name: &str, a: &Value) -> (Value, bool) {
    let _scope = metrics::enter(Default::default());
    let start = Instant::now();
    let mut b = match dispatch(name, a) {
        Ok(b) => b,
        Err(message) => {
            let mut b = json!({"ok":false,"error":message});
            if matches!(name, "batch_edit" | "edit_and_check") {
                b["do_not_retry_edit"] = json!(true);
            }
            b
        }
    };
    // Advisory diagnostics must never discard a successful edit receipt.
    let info = std::panic::catch_unwind(|| {
        let result = recovery::classify(name, &b);
        if matches!(
            result["status"].as_str(),
            Some("completed" | "passed" | "running")
        ) {
            return result;
        }
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, a).expect("digest input");
        recovery::advise(name, &b, &format!("{:x}", hash.finalize()))
    })
    .unwrap_or_else(|_| json!({"status":"unknown"}));
    let status = info["status"].as_str().unwrap_or("unknown");
    let failed = (b["ok"] == false
        || b["executed"] == false
        || b.get("error").is_some_and(|v| !v.is_null()))
        && status != "running";
    if let Some(obj) = b.as_object_mut() {
        if status == "running" {
            obj.entry("status").or_insert(json!("running"));
        } else if !matches!(status, "passed" | "completed") && (name != "context_pack" || failed) {
            obj.insert("guidance".into(), info.clone());
        }
        if name != "context_pack" {
            obj.entry("elapsed_ms")
                .or_insert_with(|| json!(start.elapsed().as_secs_f64() * 1000.));
        }
    }
    metrics::record(name, start, status, &b, false);
    (b, failed)
}
