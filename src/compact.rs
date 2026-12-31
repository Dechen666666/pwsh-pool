//! Optional aliases for tools/list. Dispatch still validates against the full native schema.
use serde_json::{json, Value};

// Each group is an explicit allowlist. Singleton tools keep all their original arguments.
const GROUPS: &[(&str, &[&str], &str)] = &[
    (
        "read",
        &[
            "check_call",
            "read_files",
            "search_files",
            "inspect_files",
            "context_pack",
            "parallel_batch",
            "execute_pipeline",
        ],
        "Use read_files for .md too. If unsure, check_call(target=group, arguments=object) validates schema only, without execution. For unfamiliar code start with context_pack(query=symbol) using Graphify and source confirmation. Prefer exact lines. Graph guides return partial source without version. All reads count. At a checkpoint narrow the request. Only for necessary review use focus_reason: final:gap | action | pass criterion. Eligible Git reads via read_files or inspect_files return version for edit. Nested items and steps use native names and args without cwd.",
    ),
    (
        "run",
        &["run_short", "start_long", "run_batch", "cancel_job"],
        "Absolute cwd. Use heavy=true for CAD or solver scripts, memory_mb for peak MiB (also per batch command). Check queue_reason, failure_diagnosis before retry. Short timeout_ms 100..10000 or long timeout_s. Review verification.missing before launching a long check. Use focused tests. For required full or final checks specify focus_reason as gap | action | pass criterion. run_batch runs 1..4 independent commands concurrently in one cwd, returning ordered results. With task_id, revision and ids in command order, run_batch reserves independent criteria before launch. Use for tests and isolated candidate builds. Resume job_id via wait. cancel_job takes only your own job_id.",
    ),
    (
        "wait",
        &["job", "collect_jobs", "wait_for"],
        "job takes job_id, collect_jobs takes job_ids. Read verification.next for independent work or await the same job. wait_for takes job_id, cwd + file, log or pid. For updated files take file_baseline=true before writing, then changed_from=file_token, stable_ms and nonempty=true. For job/collect_jobs with independent work, especially subagents, use background=true and wait_ms=120000. Retrieve wait_id via job with wait_ms=120000 to join once after independent work. Otherwise await the same ID. Never assume notification means success. Background waits >=120000 ms auto-renew up to 30 min unless auto_renew=false. Do only necessary independent work or await completion. Collect only pending_job_ids after first completion. Skip duplicate waits. Read-only.",
    ),
    (
        "edit",
        &["preflight", "edit_snapshot", "batch_edit", "edit_and_check"],
        "Check files[].editability first. For unknown risks only use preflight(cwd,files=[{path}]) without authorization. Use read version and edits on the same connection at Git root. For new files or missing/stale version use edit_snapshot, review conflicts first. Add one scoped command for edit_and_check. Never retry writes blindly.",
    ),
    (
        "graph",
        &["graph_lookup", "change_impact"],
        "Look up query, or estimate change impact with cwd, paths, symbols and available tests.",
    ),
    (
        "plan",
        &["plan_tasks"],
        "Schedule authorized workers by owned files, outputs and dependencies. Does not spawn.",
    ),
    (
        "task",
        &["task_state"],
        "Multi-step acceptance: same cwd + task_id. action=define revision=0 locks requirements [{id,title,verify,depends_on?,resources?,expect?,inputs?,artifact?}]. Split functional and strict goals. expect is an exact stdout line. For expect, inputs or a candidate artifact use run_batch with task_id, revision, ids. Include all build inputs. See closeout.ready_parallel, reusable_checks, reusable_artifacts and missing_required. record using current revision, id, status (implemented/passed/failed/blocked), short non-sensitive evidence, paths. get to refresh, invalidate on changes. stage=finish for closeout. Only address gaps, deliver when verified.",
    ),
    (
        "stats",
        &["session_stats"],
        "Connection-local call counts, failures, duplicates and timings.",
    ),
];

// Keep the argument shapes, including nested required fields. Bounds and defaults
// belong to the selected operation and can differ for fields like wait_ms.
fn shape(s: &Value, root: &Value) -> Value {
    if let Some(path) = s["$ref"].as_str().and_then(|r| r.strip_prefix('#')) {
        return shape(root.pointer(path).expect("local schema reference"), root);
    }
    let mut out = json!({});
    for key in ["type", "enum", "required", "additionalProperties"] {
        if let Some(value) = s.get(key) {
            out[key] = value.clone();
        }
    }
    if let Some(items) = s.get("items") {
        out["items"] = shape(items, root);
    }
    if let Some(choices) = s["anyOf"].as_array() {
        out["anyOf"] = Value::Array(choices.iter().map(|v| shape(v, root)).collect());
    }
    if let Some(fields) = s["properties"].as_object() {
        out["properties"] = json!({});
        for (key, field) in fields {
            // Nested read arguments reuse the same fields already shown by read.
            out["properties"][key] = match key.as_str() {
                "args" | "inspect" => json!({"type":"object"}),
                _ => shape(field, root),
            };
        }
    }
    out
}

pub fn schema() -> Vec<Value> {
    let native = crate::schema()["tools"].as_array().expect("native tools");
    let mut tools = Vec::with_capacity(GROUPS.len());
    for &(name, ops, description) in GROUPS {
        let mut input = json!({"type":"object","properties":{},"additionalProperties":false});
        let mut required = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let tool = native.iter().find(|t| t["name"] == *op).expect("native op");
            let root = &tool["inputSchema"];
            let keys = root["required"].as_array().cloned().unwrap_or_default();
            if i == 0 {
                required = keys;
            } else {
                required.retain(|k| keys.contains(k));
            }
            for (key, field) in root["properties"].as_object().expect("native fields") {
                input["properties"][key] = shape(field, root);
            }
        }
        if ops.len() > 1 {
            input["properties"]["op"] = json!({"type":"string","enum":ops});
            required.push(json!("op"));
        }
        match name {
            "wait" => input["properties"]["action"]["enum"] = json!(["status", "log"]),
            "run" => {
                input["properties"]["commands"]["minItems"] = json!(1);
                input["properties"]["commands"]["maxItems"] = json!(4);
            }
            _ => (),
        }
        input["required"] = Value::Array(required);
        let mut tool = json!({"name":name,"description":description,"inputSchema":input});
        if matches!(name, "read" | "wait" | "graph" | "plan" | "stats") {
            tool["annotations"] = json!({"readOnlyHint":true,"destructiveHint":false});
        }
        tools.push(tool);
    }
    tools
}

pub fn expand(name: &str, a: &Value) -> Result<(String, Value), String> {
    let &(_, ops, _) = GROUPS
        .iter()
        .find(|g| g.0 == name)
        .ok_or("unknown compact tool")?;
    let mut args = a.as_object().ok_or("expected object arguments")?.clone();
    let op = match (ops, args.remove("op")) {
        ([only], None) => (*only).to_owned(),
        ([_], Some(_)) => return Err(format!("{name} takes no op; omit op")),
        (_, Some(Value::String(op))) if ops.contains(&op.as_str()) => op,
        _ => return Err(format!("{name}.op must be one of {}", ops.join(", "))),
    };
    // Shared clients may attach their worker label to any call in the group.
    if matches!(
        op.as_str(),
        "preflight"
            | "check_call"
            | "batch_edit"
            | "edit_and_check"
            | "run_short"
            | "start_long"
            | "run_batch"
            | "cancel_job"
    ) && args.get("agent_id").is_some_and(Value::is_string)
    {
        args.remove("agent_id");
    }
    // Compact wait must stay read-only even when a client skips schema validation.
    if name == "wait"
        && args
            .get("action")
            .is_some_and(|action| action != "status" && action != "log")
    {
        return Err("wait.action accepts status or log. Use run op=cancel_job to cancel.".into());
    }
    Ok((op, Value::Object(args)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn routes_cover_native_tools_once() {
        let native = crate::schema()["tools"].as_array().unwrap();
        let compact = schema();
        assert_eq!(compact.len(), 8);
        let mut seen = BTreeSet::new();
        for tool in &compact {
            let name = tool["name"].as_str().unwrap();
            let fields = &tool["inputSchema"]["properties"];
            let ops = fields["op"]["enum"].as_array();
            let cases = ops.map_or_else(
                || vec![json!({})],
                |values| values.iter().map(|v| json!({"op":v})).collect(),
            );
            for case in cases {
                let (op, args) = expand(name, &case).unwrap();
                assert_eq!(args, json!({}));
                let def = native.iter().find(|t| t["name"] == op).unwrap();
                for key in def["inputSchema"]["properties"].as_object().unwrap().keys() {
                    assert!(fields.get(key).is_some(), "{name}.{op} missing {key}");
                }
                assert!(seen.insert(op));
            }
        }
        assert_eq!(seen.len(), native.len());
        assert!(seen.contains("wait_for"));
        assert!(json!(compact).to_string().len() < json!(native).to_string().len());
    }

    #[test]
    fn native_action_and_nested_fields_survive() {
        let a = json!({"op":"job","job_id":"abc","action":"status","wait_ms":20});
        let (op, args) = expand("wait", &a).unwrap();
        assert_eq!(op, "job");
        assert_eq!(args, json!({"job_id":"abc","action":"status","wait_ms":20}));
        let task = json!({"cwd":"C:/src","task_id":"a","action":"get"});
        assert_eq!(expand("task", &task).unwrap(), ("task_state".into(), task));
        let tools = schema();
        let read = tools.iter().find(|t| t["name"] == "read").unwrap();
        let input = &read["inputSchema"];
        let req = json!({"op":"read_files","cwd":"C:/src","files":[{"path":"lib.rs","end":null}]});
        assert!(crate::valid(&req, input, input));
        assert_eq!(expand("read", &req).unwrap().1["files"], req["files"]);
    }

    #[test]
    fn wait_cannot_cancel_even_without_client_validation() {
        let tools = schema();
        let wait = tools.iter().find(|t| t["name"] == "wait").unwrap();
        assert_eq!(wait["annotations"]["readOnlyHint"], true);
        let shape = &wait["inputSchema"];
        let cancel = json!({"op":"job","job_id":"abc","action":"cancel"});
        assert!(!crate::valid(&cancel, shape, shape));
        assert!(expand("wait", &cancel).unwrap_err().contains("cancel_job"));
        let args = json!({"op":"cancel_job","job_id":"abc"});
        assert_eq!(
            expand("run", &args).unwrap(),
            ("cancel_job".into(), json!({"job_id":"abc"}))
        );
        assert!(expand("wait", &args).is_err());
        assert!(expand("run", &json!({})).unwrap_err().contains("run_batch"));
    }

    #[test]
    fn batch_shape_is_bounded_and_uses_shared_cwd() {
        let tools = schema();
        let run = tools.iter().find(|t| t["name"] == "run").unwrap();
        let compact = &run["inputSchema"];
        let native = crate::schema()["tools"].as_array().unwrap();
        let batch = &native.iter().find(|t| t["name"] == "run_batch").unwrap()["inputSchema"];
        for n in [0, 1, 4, 5] {
            let commands = vec![json!({"command":"pwd","timeout_ms":500}); n];
            let a = json!({"op":"run_batch","cwd":"C:/repo","commands":commands});
            let (_, fields) = expand("run", &a).unwrap();
            let ok = (1..=4).contains(&n);
            assert_eq!(crate::valid(&a, compact, compact), ok);
            assert_eq!(crate::valid(&fields, batch, batch), ok);
        }
        let a = json!({"cwd":"C:/repo","commands":[{"cwd":"D:/other","command":"pwd"}]});
        assert!(!crate::valid(&a, batch, batch));
    }

    #[test]
    fn no_fallback_to_native_or_other_groups() {
        assert!(expand("run_short", &json!({})).is_err());
        assert!(expand("read", &json!({"op":"batch_edit"})).is_err());
        assert!(expand("read", &json!({"op":true})).is_err());
        assert!(expand("run", &json!({})).is_err());
        assert!(expand("stats", &json!({"op":"job"})).is_err());
        assert!(expand("stats", &Value::Null).is_err());
    }
}
