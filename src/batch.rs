//! Submit independent commands concurrently without widening the read pipeline's allowlist.
use super::{guarded, measured, metrics, recovery, validate, Reply};
use serde_json::{json, Value};
use std::path::Path;
use std::thread;

fn prepare(a: &Value) -> Result<Vec<Value>, String> {
    // Check the entire batch before a worker can have any side effects.
    validate("run_batch", a)?;
    let cwd = a["cwd"].as_str().ok_or("Missing cwd")?;
    let path = Path::new(cwd);
    if cwd.contains('\0')
        || !cwd.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || cwd.as_bytes().get(1) != Some(&b':')
        || !path.is_absolute()
        || !path.is_dir()
    {
        return Err("cwd must be an existing absolute local Windows directory".into());
    }
    let mut requests = Vec::new();
    for (index, item) in a["commands"].as_array().unwrap().iter().enumerate() {
        let cmd = item["command"].as_str().unwrap();
        if cmd.trim().is_empty() || cmd.contains('\0') {
            return Err(format!("commands[{index}].command: blank or contains NUL"));
        }
        if crate::blocked_write(path, cmd) {
            return Err(format!(
                "commands[{index}].command: use a versioned edit for source changes"
            ));
        }
        let mut request = item.clone();
        request["cwd"] = a["cwd"].clone();
        validate("run_short", &request).map_err(|why| format!("commands[{index}]: {why}"))?;
        requests.push(request);
    }
    Ok(requests)
}

pub(super) fn run(a: &Value) -> Reply {
    let requests = prepare(a)?;
    if let Some(stop) = crate::finish::before("run_batch", a) {
        return Ok(stop);
    }
    let token = metrics::capture();
    let results = thread::scope(|scope| {
        let workers: Vec<_> = requests
            .iter()
            .map(|request| {
                let token = token.clone();
                thread::Builder::new().spawn_scoped(scope, move || {
                    let _scope = metrics::enter(token);
                    measured("run_short", || guarded("run_short", request, true))
                })
            })
            .collect();
        // Join in request order. A worker error never drops another job's handle.
        workers
            .into_iter()
            .map(|worker| match worker {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err("Worker failed; check effects before retrying".into()))
                    .unwrap_or_else(|error| json!({"ok":false,"error":error})),
                Err(error) => json!({"ok":false,"executed":false,"error":error.to_string()}),
            })
            .collect()
    });
    Ok(summarize(results))
}

fn summarize(mut results: Vec<Value>) -> Value {
    let mut failed = 0;
    let mut running = 0;
    let mut truncated = false;
    let mut partial = false;
    for row in &mut results {
        let info = recovery::classify("run_short", row);
        truncated |= row["truncated"] == true;
        let status = match info["status"].as_str() {
            Some("running") => {
                running += 1;
                "running"
            }
            Some("passed" | "completed") => "completed",
            Some("partial") if row["exit_code"] == 0 => {
                partial = true;
                "partial"
            }
            _ => {
                failed += 1;
                "failed"
            }
        };
        row["status"] = json!(status);
        if matches!(status, "partial" | "failed") {
            row["guidance"] = info;
        }
    }
    let status = if failed > 0 {
        "failed"
    } else if running > 0 {
        "running"
    } else if partial {
        "partial"
    } else {
        "completed"
    };
    let completed = results.len() - running - failed;
    json!({"ok":failed==0,"status":status,"results":results,"truncated":truncated,
        "counts":{"failed":failed,"running":running,"completed":completed}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_rejects_late_invalid_commands() {
        let cwd = std::env::current_dir().unwrap();
        for invalid in [
            json!({"command":"  "}),
            json!({"command":"pwd\0"}),
            json!({"command":"pwd","timeout_ms":99}),
            json!({"command":"pwd","cwd":"other"}),
        ] {
            let args = json!({"cwd":cwd,"commands":[{"command":"pwd"},invalid]});
            assert!(prepare(&args).is_err());
        }
        let args = json!({"cwd":cwd,"commands":[{"command":"pwd"},{"command":"pwd"}]});
        assert_eq!(prepare(&args).unwrap().len(), 2);
    }

    #[test]
    fn mixed_results_retain_failures_and_job_ids_in_order() {
        let pending = json!({"running":true,"job_id":"later","exit_code":null});
        let clipped = json!({"exit_code":0,"truncated":true,"job_id":"log"});
        let mixed = summarize(vec![
            json!({"exit_code":3}),
            pending.clone(),
            clipped.clone(),
        ]);
        assert_eq!(mixed["ok"], false);
        assert_eq!(mixed["status"], "failed");
        assert_eq!(mixed["results"][0]["exit_code"], 3);
        assert_eq!(mixed["results"][1]["job_id"], "later");
        assert_eq!(mixed["results"][2]["job_id"], "log");
        assert_eq!(mixed["counts"]["running"], 1);
        let active = summarize(vec![clipped.clone(), pending]);
        assert_eq!(active["status"], "running");
        assert_eq!(active["ok"], true);
        assert_eq!(summarize(vec![clipped])["status"], "partial");
    }
}
