//! One dispatch boundary for native and composite calls.
use crate::{graph, guard, metrics, recovery};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Instant;

#[path = "batch.rs"]
mod batch;

type Reply = Result<Value, String>;
pub fn base(name: &str, a: &Value) -> Reply {
    crate::call(name, a)
}

pub(crate) fn validate(name: &str, a: &Value) -> Result<(), String> {
    let spec = crate::schema()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == name)
        .ok_or("Unknown primitive")?;
    let shape = &spec["inputSchema"];
    if !crate::valid(a, shape, shape) {
        let detail = crate::validation_error(a, shape, shape);
        return Err(format!("Invalid arguments for {name}: {detail}"));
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
    guarded(name, a, internal)
}

fn guarded(name: &str, a: &Value, internal: bool) -> Reply {
    // Batch workers have already been admitted together. Never interrupt a committed edit's check.
    if !internal {
        if let Some(stop) = crate::finish::before(name, a) {
            return Ok(stop);
        }
    }
    if !internal && matches!(name, "read_files" | "inspect_files") {
        if let Some(guide) = crate::guide::route(name, a) {
            return Ok(guide);
        }
    }
    if let Err(why) = guard::before(name, a) {
        let mut result = json!({"ok":false,"executed":false,"focus":why});
        if why.starts_with("A matching check exited with code 0.") {
            result["previous_check"] = json!({"exit_code":0,"within_seconds":180,
                "basis":"Matching command and workspace metadata, clean output. Historical only. Verify affected inputs and run mandatory final checks with focus_reason."});
        }
        return Ok(result);
    }
    if internal {
        metrics::sent();
    }
    let mut result = if !internal && matches!(name, "read_files" | "inspect_files") {
        crate::files::dispatch_versioned(name, a)
    } else {
        base(name, a)
    };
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
    measured(name, || {
        check_memory_cwd(name, a)?;
        primitive(name, a, true)
    })
}

fn measured(name: &str, invoke: impl FnOnce() -> Reply) -> Reply {
    let start = Instant::now();
    let r = invoke();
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

// A batch shares a single cwd. Check it once before dispatching any worker.
fn check_memory_cwd(name: &str, a: &Value) -> Result<(), String> {
    use std::path::{Component, Path, Prefix};
    let Some(cwd) = a["cwd"].as_str() else {
        return Ok(());
    };
    if matches!(name, "read_files" | "inspect_files")
        || crate::installation::get().memory_roots.is_empty()
    {
        return Ok(());
    }
    let path = Path::new(cwd);
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    {
        return Err("cwd must be an absolute local drive path".into());
    }
    let protected = if matches!(name, "run_short" | "start_long" | "run_batch") {
        let real = path
            .canonicalize()
            .map_err(|_| "Cannot verify shell cwd against read-only memory roots")?;
        crate::files::memory_protected(&real)
    } else {
        crate::files::memory_protected(path)
    };
    if protected {
        return Err(
            "Forbidden memory cwd: use read_files or inspect_files with named Markdown files"
                .into(),
        );
    }
    Ok(())
}

// Reject the entire request before starting a sibling command or committing edits.
pub(crate) fn check_idle(name: &str, a: &Value) -> Result<(), String> {
    let items = match name {
        "run_short" | "start_long" | "edit_and_check" => std::slice::from_ref(a),
        "run_batch" => a["commands"].as_array().map_or(&[][..], Vec::as_slice),
        _ => return Ok(()),
    };
    if items.iter().any(|item| {
        item["command"]
            .as_str()
            .is_some_and(crate::routing::idle_command)
    }) {
        return Err(crate::routing::IDLE_REASON.into());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn idle_preflight_covers_every_command_before_dispatch() {
    let idle = json!({"command":"Start-Sleep -Seconds 5"});
    let expected = Err(crate::routing::IDLE_REASON.to_owned());
    for name in ["run_short", "start_long", "edit_and_check"] {
        assert_eq!(check_idle(name, &idle), expected);
    }
    let batch = json!({"commands":[{"command":"pwd"}, idle]});
    assert_eq!(check_idle("run_batch", &batch), expected);
    assert!(check_idle("wait_for", &idle).is_ok());
    assert!(check_idle("run_short", &json!({"command":"sleep 1; echo done"})).is_ok());
}

fn dispatch(name: &str, a: &Value) -> Reply {
    check_idle(name, a)?;
    check_memory_cwd(name, a)?;
    match name {
        "preflight" => crate::capability::check(a),
        "check_call" => Ok(crate::guide14::check(a)),
        "run_batch" => batch::run(a),
        "cancel_job" => {
            let request = json!({"job_id":a["job_id"],"action":"cancel"});
            primitive("job", &request, false)
        }
        "context_pack" => crate::context::run(a),
        "parallel_batch" | "execute_pipeline" => {
            if let Some(stop) = crate::finish::before(name, a) {
                return Ok(stop);
            }
            crate::pipeline::run(name, a)
        }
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
    if name == "check_call" && b["ok"] == true {
        metrics::record(name, start, "completed", &b, false);
        return (b, false);
    }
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
    crate::wait::advise(name, a, &mut b);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::finish::advise(name, a, &mut b);
    }));
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::coverage::observe(name, a, &mut b);
    }))
    .is_err()
        && b.is_object()
    {
        b["verification"] =
            json!({"status":"unknown","next":"Review missing evidence before delivery."});
        if b["finish"]["action"] == "deliver" {
            b["finish"]["action"] = json!("review_evidence");
        }
    }
    crate::progress::observe(name, a, &mut b);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::advice::annotate(name, a, &mut b);
    }));
    metrics::record(name, start, status, &b, false);
    (b, failed)
}
