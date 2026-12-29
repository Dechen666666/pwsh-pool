//! Optional aliases for tools/list. Dispatch still validates against the full native schema.
use serde_json::{json, Value};

// Each group is an explicit allowlist. Singleton tools keep all their original arguments.
const GROUPS: &[(&str, &[&str], &str)] = &[
    (
        "read",
        &[
            "read_files",
            "search_files",
            "inspect_files",
            "context_pack",
            "parallel_batch",
            "execute_pipeline",
        ],
        "Use files for slices, patterns for search, inspect_files for mixed reads, query for context_pack. Independent items or dependent steps take native read tool names and args without cwd.",
    ),
    (
        "run",
        &["run_short", "start_long"],
        "Absolute cwd. Short timeout_ms or long timeout_s. Resume job_id via wait on this connection.",
    ),
    (
        "wait",
        &["job", "collect_jobs", "wait_for"],
        "job takes job_id, collect_jobs takes job_ids. wait_for takes job_id, cwd + file, log or pid. Use action=cancel only on your own job.",
    ),
    (
        "edit",
        &["edit_snapshot", "batch_edit", "edit_and_check"],
        "Snapshot files at Git root with optional inspect arguments excluding cwd. Apply version and edits on this connection. Add one scoped command for edit_and_check. Never retry writes blindly.",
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
        "Shared task progress. Use revision=0 to define, current revision to update. Short non-sensitive evidence only.",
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
        input["required"] = Value::Array(required);
        let mut tool = json!({"name":name,"description":description,"inputSchema":input});
        if matches!(name, "read" | "graph" | "plan" | "stats") {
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
        ([_], Some(_)) => return Err("unexpected op".into()),
        (_, Some(Value::String(op))) if ops.contains(&op.as_str()) => op,
        _ => return Err("missing or invalid op for compact tool".into()),
    };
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
    fn no_fallback_to_native_or_other_groups() {
        assert!(expand("run_short", &json!({})).is_err());
        assert!(expand("read", &json!({"op":"batch_edit"})).is_err());
        assert!(expand("read", &json!({"op":true})).is_err());
        assert!(expand("run", &json!({})).is_err());
        assert!(expand("stats", &json!({"op":"job"})).is_err());
        assert!(expand("stats", &Value::Null).is_err());
    }
}
