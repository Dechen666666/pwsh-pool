//! Bounded workflows over the guarded read primitives.
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

type Res<T> = Result<T, String>;
type Invoke<'a> = dyn Fn(&str, &Value) -> Res<Value> + Sync + 'a;
const MAX_LINE: usize = i32::MAX as usize;

// Include the separator spaces used by clients serializing JSON with default spacing.
pub(super) fn size(v: &Value) -> usize {
    fn spaces(v: &Value) -> usize {
        match v {
            Value::Object(m) => {
                m.len() + m.len().saturating_sub(1) + m.values().map(spaces).sum::<usize>()
            }
            Value::Array(a) => a.len().saturating_sub(1) + a.iter().map(spaces).sum::<usize>(),
            _ => 0,
        }
    }
    v.to_string().chars().count() + spaces(v)
}

pub(super) fn truth(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::String(s) => !s.is_empty(),
    }
}

pub(super) fn failed(body: &Value) -> bool {
    !body.is_object()
        || !truth(body)
        || matches!(
            body["status"].as_str(),
            Some("failed" | "error" | "cancelled" | "timed_out" | "skipped")
        )
        || body["ok"] == false
        || body["executed"] == false
        || body.get("exit_code").is_some_and(|v| v != 0)
        || ["error", "timed_out", "cancelled", "running"]
            .iter()
            .any(|k| truth(&body[*k]))
}

pub(super) fn incomplete(body: &Value) -> bool {
    body["status"] == "partial"
        || ["skipped", "truncated", "stderr"]
            .iter()
            .any(|k| truth(&body[*k]))
        || body["files"].as_array().is_some_and(|files| {
            files
                .iter()
                .any(|f| truth(&f["error"]) || truth(&f["truncated"]))
        })
}

pub(super) fn fields(v: &Value, allowed: &[&str]) -> Res<()> {
    let obj = v.as_object().ok_or("Expected an object")?;
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err("Unknown or unsupported fields".into());
    }
    Ok(())
}

pub(super) fn number(v: Option<&Value>, default: usize, min: usize, max: usize) -> Res<usize> {
    match v {
        None => Ok(default),
        Some(n) => n
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("Expected integer {min}..{max}")),
    }
}

fn list(v: &Value, min: usize, max: usize) -> Res<&[Value]> {
    v.as_array()
        .filter(|a| (min..=max).contains(&a.len()))
        .map(Vec::as_slice)
        .ok_or_else(|| "Invalid list length".into())
}

fn text(v: &Value, max: usize) -> Res<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains('\0') && s.chars().count() <= max)
        .ok_or_else(|| "Invalid string".into())
}

// Treat both separators as Windows separators even in portable unit tests.
pub(super) fn root(s: &str) -> Res<String> {
    let s = s.replace('\\', "/");
    if !s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || s.get(1..3) != Some(":/")
        || s.contains('\0')
        || s[3..]
            .split('/')
            .any(|p| p.contains(':') || (p != "." && p.ends_with([' ', '.'])))
    {
        return Err("Expected an absolute local Windows cwd".into());
    }
    Ok(s.split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/"))
}

pub(super) fn project() -> Option<String> {
    root(&std::env::var("PWSH_POOL_PROJECT_ROOT").ok()?).ok()
}

// Component boundaries matter, including for Unicode Windows paths.
pub(super) fn relative<'a>(path: &'a str, base: &str) -> Option<&'a str> {
    let mut rest = path;
    for component in base.split('/') {
        let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if name.to_lowercase() != component.to_lowercase() {
            return None;
        }
        rest = tail;
    }
    Some(rest)
}

fn path(v: &Value, dir: bool, max: usize) -> Res<&str> {
    let s = text(v, max)?;
    if s.starts_with(['\\', '/'])
        || s.contains(':')
        || (!dir && s.split(['\\', '/']).all(|p| p == "." || p.is_empty()))
        || s.split(['\\', '/'])
            .any(|p| p != "." && p.ends_with([' ', '.']))
    {
        return Err("Expected a relative project path".into());
    }
    Ok(s)
}

fn validate(tool: &str, args: &Value, dynamic: bool, parallel: bool) -> Res<()> {
    let path_limit = if parallel { 512 } else { 1024 };
    let search = [
        "patterns",
        "base",
        "globs",
        "regex",
        "case_sensitive",
        "max_hits",
        "context",
    ];
    match tool {
        "read_files" => fields(args, &["files", "focus_reason"])?,
        "search_files" => fields(args, &search)?,
        "inspect_files" => {
            let mut all = search.to_vec();
            all.extend([
                "files",
                "paths",
                "dirs",
                "max_entries",
                "focus_reason",
                "compact",
            ]);
            fields(args, &all)?;
        }
        "graph_lookup" if !dynamic => {
            fields(args, &["query", "scope", "limit"])?;
            text(&args["query"], 120)?;
            if let Some(scope) = args.get("scope") {
                if parallel || scope != "" {
                    path(scope, true, path_limit)?;
                }
            }
            number(args.get("limit"), 10, 1, 20)?;
            return Ok(());
        }
        _ => return Err("Only read-only primitives allowed".into()),
    }
    if dynamic {
        if tool != "read_files" || args.get("files").is_some() {
            return Err("from_hits requires read_files without files".into());
        }
    } else if !["patterns", "files", "dirs", "paths"]
        .iter()
        .any(|k| args.get(*k).is_some())
    {
        return Err("Missing read target".into());
    }
    if let Some(files) = args.get("files") {
        for f in list(files, 1, if parallel { 32 } else { 5 })? {
            fields(f, &["path", "start", "end"])?;
            path(&f["path"], false, path_limit)?;
            let bound = |key: &str| f.get(key).filter(|v| parallel || !v.is_null());
            let start = number(bound("start"), 1, 1, MAX_LINE)?;
            number(bound("end"), MAX_LINE, start, MAX_LINE)?;
        }
    }
    if let Some(reason) = args.get("focus_reason") {
        if text(reason, if parallel { 1024 } else { 512 })?
            .trim()
            .chars()
            .count()
            < 3
        {
            return Err("Specify a reason".into());
        }
    }
    for (field, cap) in [
        ("paths", 32),
        ("dirs", 16),
        ("globs", if parallel { 32 } else { 16 }),
    ] {
        if let Some(values) = args.get(field) {
            for value in list(values, 1, cap)? {
                path(value, field != "globs", path_limit)?;
            }
        }
    }
    if let Some(patterns) = args.get("patterns") {
        for pattern in list(patterns, 1, 16)? {
            text(pattern, 1024)?;
        }
    }
    if let Some(base) = args.get("base") {
        path(base, true, path_limit)?;
    }
    for flag in ["regex", "case_sensitive"] {
        if args.get(flag).is_some_and(|v| !v.is_boolean()) {
            return Err("Expected a boolean".into());
        }
    }
    number(
        args.get("max_hits"),
        20,
        1,
        if parallel { 300 } else { 100 },
    )?;
    number(args.get("context"), 0, 0, 10)?;
    number(args.get("max_entries"), 20, 1, 300)?;
    Ok(())
}

struct Step<'a> {
    id: &'a str,
    tool: &'a str,
    args: Value,
    deps: HashSet<&'a str>,
    source: Option<&'a str>,
    radius: usize,
    cap: usize,
}

fn plan(a: &Value) -> Res<Vec<Step<'_>>> {
    let mut steps = Vec::new();
    let mut ids = HashSet::new();
    for step in list(&a["steps"], 1, 8)? {
        fields(
            step,
            &[
                "id",
                "tool",
                "args",
                "depends_on",
                "from_hits",
                "radius",
                "max_hits",
            ],
        )?;
        let id = text(&step["id"], 24)?;
        if !id.as_bytes()[0].is_ascii_alphabetic()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !ids.insert(id)
        {
            return Err("Invalid or duplicate id".into());
        }
        let tool = text(&step["tool"], 32)?;
        let args = step.get("args").cloned().unwrap_or_else(|| json!({}));
        let source = step.get("from_hits").map(|v| text(v, 24)).transpose()?;
        validate(tool, &args, source.is_some(), false)?;
        let mut deps = HashSet::new();
        if let Some(values) = step.get("depends_on") {
            for dep in list(values, 0, 7)? {
                if !deps.insert(text(dep, 24)?) {
                    return Err("Duplicate dependency".into());
                }
            }
        }
        if let Some(src) = source {
            deps.insert(src);
        } else if step.get("radius").is_some() || step.get("max_hits").is_some() {
            return Err("Hit options need from_hits".into());
        }
        steps.push(Step {
            id,
            tool,
            args,
            deps,
            source,
            radius: number(step.get("radius"), 2, 0, 20)?,
            cap: number(step.get("max_hits"), 3, 1, 5)?,
        });
    }
    for step in &steps {
        if !step.deps.is_subset(&ids) {
            return Err("Unknown dependency".into());
        }
        if let Some(src) = step.source {
            if !steps
                .iter()
                .any(|s| s.id == src && s.args.get("patterns").is_some())
            {
                return Err("Expected a search dependency".into());
            }
        }
    }
    let mut order = Vec::new();
    let mut done = HashSet::new();
    while !steps.is_empty() {
        let (ready, rest): (Vec<_>, Vec<_>) =
            steps.into_iter().partition(|s| s.deps.is_subset(&done));
        if ready.is_empty() {
            return Err("Circular dependency".into());
        }
        done.extend(ready.iter().map(|s| s.id));
        order.extend(ready);
        steps = rest;
    }
    Ok(order)
}

fn slices(body: &Value, radius: usize, cap: usize) -> Res<Vec<Value>> {
    let mut files = Vec::new();
    let Some(matches) = body.get("matches") else {
        return Ok(files);
    };
    for hit in matches.as_array().ok_or("Bad search output")? {
        let line = number(Some(&hit["line"]), 0, 1, MAX_LINE - 20)?;
        let name = path(&hit["path"], false, 1024)?;
        let file = json!({
            "path": name, "start": line.saturating_sub(radius).max(1), "end": line + radius
        });
        if !files.contains(&file) {
            files.push(file);
        }
        if files.len() == cap {
            break;
        }
    }
    Ok(files)
}

fn classify(body: &Value, parallel: bool) -> &'static str {
    if failed(body) || (!parallel && truth(&body["stderr"])) {
        "failed"
    } else if incomplete(body) {
        "partial"
    } else {
        "ok"
    }
}

#[test]
fn explicit_status_and_empty_responses_block_dependents() {
    let args = json!({"cwd":"C:/demo","on_error":"skip","steps":[
        {"id":"q","tool":"search_files","args":{"patterns":["x"]}},
        {"id":"r","tool":"read_files","from_hits":"q"}
    ]});
    for (body, status) in [
        (json!({}), "failed"),
        (json!({"status":"failed"}), "failed"),
        (json!({"status":"partial"}), "partial"),
    ] {
        assert_eq!(classify(&body, true), status);
        let deadline = Instant::now() + Duration::from_secs(30);
        let out = execute(&args, 1600, deadline, &|tool, _| {
            assert_eq!(tool, "search_files");
            Ok(body.clone())
        })
        .unwrap();
        assert_eq!(out["steps"]["q"]["status"], status);
        assert_eq!(out["steps"]["r"]["reason"], "dependency");
    }
}

fn execute(a: &Value, limit: usize, deadline: Instant, invoke: &Invoke<'_>) -> Res<Value> {
    fields(a, &["cwd", "steps", "max_chars", "on_error", "agent_id"])?;
    let skip = match a.get("on_error").map(Value::as_str) {
        None | Some(Some("stop")) => false,
        Some(Some("skip")) => true,
        _ => return Err("Unknown on_error".into()),
    };
    let steps = plan(a)?;
    let reserve = 36 * steps.len();
    let mut out = json!({"ok":false,"status":"partial","steps":{}});
    for step in &steps {
        out["steps"][step.id] = json!({"status":"skipped"});
    }
    let mut stop = None;
    for mut step in steps {
        let id = step.id;
        let dependency = step.deps.iter().any(|d| out["steps"][*d]["status"] != "ok");
        if stop.is_none() && !dependency && size(&out) + 160 + reserve > limit {
            stop = Some("budget");
        }
        if stop.is_some() || dependency {
            out["steps"][id]["reason"] = json!(stop.unwrap_or("dependency"));
            continue;
        }
        if step.tool != "graph_lookup" {
            step.args["cwd"] = a["cwd"].clone();
        }
        if let Some(src) = step.source {
            match slices(&out["steps"][src]["result"], step.radius, step.cap) {
                Ok(files) if files.is_empty() => {
                    out["steps"][id]["reason"] = json!("no_hits");
                    continue;
                }
                Ok(files) => step.args["files"] = Value::Array(files),
                Err(_) => {
                    out["steps"][id] = json!({"status":"failed", "reason":"ValueError"});
                    if !skip {
                        stop = Some("stopped");
                    }
                    continue;
                }
            }
        }
        if Instant::now() >= deadline {
            stop = Some("deadline");
            out["steps"][id]["reason"] = json!("deadline");
            continue;
        }
        match invoke(step.tool, &step.args) {
            Err(_) => out["steps"][id] = json!({"status":"failed","reason":"RuntimeError"}),
            Ok(body) => {
                out["steps"][id]["status"] = json!(classify(&body, false));
                out["steps"][id]["result"] = body;
                if size(&out) + reserve > limit {
                    let row = &mut out["steps"][id];
                    let preview = row["result"].to_string();
                    *row = json!({"status":"partial","reason":"budget"});
                    stop = Some("budget");
                    let room = limit.saturating_sub(size(&out) + reserve + 30);
                    if room > 64 {
                        out["steps"][id]["preview"] =
                            json!(preview.chars().take(room / 2).collect::<String>());
                        if size(&out) + reserve > limit {
                            out["steps"][id].as_object_mut().unwrap().remove("preview");
                        }
                    }
                }
            }
        }
        if !skip && stop.is_none() && out["steps"][id]["status"] != "ok" {
            stop = Some("stopped");
        }
    }
    let rows = out["steps"].as_object().unwrap();
    if rows.values().all(|r| r["status"] == "ok") {
        out["ok"] = json!(true);
        out["status"] = json!("ok");
    } else if rows.values().any(|r| r["status"] == "failed")
        && rows
            .values()
            .all(|r| r["status"] == "failed" || r["status"] == "skipped")
    {
        out["status"] = json!("failed");
    }
    Ok(out)
}

fn bound(row: &mut Value, limit: usize) {
    if size(row) <= limit {
        return;
    }
    let failure = row["status"] == "failed";
    let mut payload = row.get("result").unwrap_or(&row["error"]);
    if failure && payload.is_object() {
        if let Some(detail) = ["error", "stderr", "focus"]
            .iter()
            .find_map(|k| payload.get(*k).filter(|v| truth(v)))
        {
            payload = detail;
        }
    }
    let preview = payload
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| payload.to_string());
    let (status, field) = if failure {
        ("failed", "error")
    } else {
        ("partial", "preview")
    };
    *row = json!({"status":status, "truncated":true});
    row[field] = json!("");
    let mut room = limit.saturating_sub(size(row));
    let mut prefix = String::new();
    for ch in preview.chars() {
        let width = match ch {
            '"' | '\\' | '\r' | '\n' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => 1,
        };
        if room < width {
            break;
        }
        room -= width;
        prefix.push(ch);
    }
    row[field] = Value::String(prefix);
}

fn parallel(a: &Value, limit: usize, deadline: Instant, invoke: &Invoke<'_>) -> Res<Value> {
    fields(a, &["cwd", "items", "max_chars", "agent_id"])?;
    let mut jobs = Vec::new();
    let mut offsets = HashMap::new();
    let mut sources = Vec::new();
    for (index, item) in list(&a["items"], 1, 8)?.iter().enumerate() {
        fields(item, &["tool", "args"])?;
        let tool = text(&item["tool"], 32)?;
        let mut args = item["args"].clone();
        validate(tool, &args, false, true)?;
        if tool != "graph_lookup" {
            args["cwd"] = a["cwd"].clone();
        }
        let mut key = args.clone();
        for field in ["regex", "case_sensitive", "context"] {
            if !truth(&key[field]) {
                key.as_object_mut().unwrap().remove(field);
            }
        }
        let source = *offsets.entry((tool, key.to_string())).or_insert(index);
        sources.push(source);
        if index == source {
            jobs.push((index, tool, args));
        }
    }
    let unique = jobs.len();
    let mut rows = vec![Value::Null; sources.len()];
    let execute_one = |(index, tool, args): &(usize, &str, Value)| {
        let row = if Instant::now() >= deadline {
            json!({"status":"failed","error":"TimeoutError: deadline reached before dispatch"})
        } else {
            match invoke(tool, args) {
                Ok(body) => json!({"status":classify(&body, true), "result":body}),
                Err(e) => {
                    json!({"status":"failed","error":e.chars().take(240).collect::<String>()})
                }
            }
        };
        (*index, row)
    };
    // One worker plus the caller. A shared queue keeps both busy on uneven reads.
    let queue = std::sync::Mutex::new(jobs.iter());
    let drain = || {
        std::iter::from_fn(|| queue.lock().unwrap().next())
            .map(execute_one)
            .collect::<Vec<_>>()
    };
    let completed = if unique > 1 {
        let token = crate::metrics::capture();
        std::thread::scope(|scope| {
            let work = &drain;
            let handle = scope.spawn(move || {
                let _scope = crate::metrics::enter(token);
                work()
            });
            let mut mine = drain();
            mine.extend(handle.join().map_err(|_| "Read worker failed")?);
            Ok::<_, String>(mine)
        })?
    } else {
        drain()
    };
    let mut order = Vec::new();
    for (index, row) in completed {
        order.push((size(&row), index));
        rows[index] = row;
    }
    order.sort_unstable();
    let mut available = limit - 128 - 2 * unique - 64 * (sources.len() - unique);
    for (n, (_, index)) in order.into_iter().enumerate() {
        bound(&mut rows[index], available / (unique - n));
        available -= size(&rows[index]);
    }
    for (index, source) in sources.into_iter().enumerate() {
        if source != index {
            rows[index] = json!({"status":rows[source]["status"],"duplicate_of":source});
        }
    }
    let ok = rows.iter().all(|row| row["status"] == "ok");
    let status = if ok {
        "ok"
    } else if rows.iter().all(|row| row["status"] == "failed") {
        "failed"
    } else {
        "partial"
    };
    let truncated = rows
        .iter()
        .any(|r| truth(&r["truncated"]) || truth(&r["result"]["truncated"]));
    Ok(json!({"ok":ok, "status":status, "unique":unique, "results":rows, "truncated":truncated}))
}

fn workflow(name: &str, a: &Value, deadline: Instant, invoke: &Invoke<'_>) -> Res<Value> {
    match name {
        "execute_pipeline" => execute(
            a,
            number(a.get("max_chars"), 12000, 1600, 24000)?,
            deadline,
            invoke,
        ),
        "parallel_batch" => parallel(
            a,
            number(a.get("max_chars"), 12000, 2048, 32000)?,
            deadline,
            invoke,
        ),
        _ => Err("Unsupported workflow".into()),
    }
}

pub fn run(name: &str, a: &Value) -> Res<Value> {
    let cwd = root(text(
        &a["cwd"],
        if name == "parallel_batch" { 512 } else { 1024 },
    )?)?;
    let graph_allowed = project().is_some_and(|base| relative(&cwd, &base).is_some())
        || crate::auto_graph::available(std::path::Path::new(&cwd)).is_some();
    workflow(
        name,
        a,
        Instant::now() + Duration::from_secs(30),
        &|tool, args| {
            if tool == "graph_lookup" && !graph_allowed {
                return Err("Graph outside project".into());
            }
            if tool == "graph_lookup" {
                let mut bound = args.clone();
                bound["cwd"] = a["cwd"].clone();
                return crate::runtime::inner(tool, &bound);
            }
            if let Some(id) = a.get("agent_id") {
                let mut bound = args.clone();
                bound["agent_id"] = id.clone();
                return crate::runtime::inner(tool, &bound);
            }
            crate::runtime::inner(tool, args)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn coordinates_only_and_preflight() {
        let mut a = json!({"cwd":"C:/demo", "steps":[
            {"id":"read","tool":"read_files","from_hits":"find"},
            {"id":"find","tool":"search_files","args":{"patterns":["demo"]}}
        ]});
        let result = execute(&a, 1600, deadline(), &|tool, args| {
            if tool == "search_files" {
                let hit = json!({"path":"a.rs","line":1,"text":"ignored"});
                Ok(json!({"matches":[hit,hit]}))
            } else {
                assert_eq!(
                    args,
                    &json!({"cwd":"C:/demo","files":[{"path":"a.rs","start":1,"end":3}]})
                );
                Ok(json!({"exit_code":0}))
            }
        })
        .unwrap();
        assert_eq!(result["status"], "ok");
        for unsafe_path in ["../x", "D:/a", r"\\server\x", "a:b", "a/../b"] {
            let result = execute(&a, 1600, deadline(), &|tool, _| {
                assert_eq!(tool, "search_files");
                Ok(json!({"matches":[{"path":unsafe_path,"line":2}]}))
            })
            .unwrap();
            assert_eq!(result["steps"]["read"]["status"], "failed");
        }
        a["steps"][1]["depends_on"] = json!(["read"]);
        assert!(execute(&a, 1600, deadline(), &|_, _| panic!()).is_err());
        a["steps"][1]["tool"] = json!("batch_edit");
        assert!(execute(&a, 1600, deadline(), &|_, _| panic!()).is_err());
    }

    #[test]
    fn stop_skip_and_budgets() {
        let mut a = json!({"cwd":"C:/demo","steps":[
            {"id":"q","tool":"search_files","args":{"patterns":["x"]}},
            {"id":"r","tool":"read_files","from_hits":"q"},
            {"id":"i","tool":"inspect_files","args":{"dirs":["."]}}
        ]});
        for policy in ["skip", "stop"] {
            a["on_error"] = json!(policy);
            let out = execute(&a, 1600, deadline(), &|tool, _| {
                assert_ne!(tool, "read_files");
                Ok(json!({"skipped":usize::from(tool == "search_files")}))
            })
            .unwrap();
            assert_eq!(out["steps"]["r"]["status"], "skipped");
            assert_eq!(out["steps"]["i"]["status"] == "ok", policy == "skip");
        }
        let out = execute(&a, 1600, Instant::now(), &|_, _| panic!()).unwrap();
        assert_eq!(out["steps"]["q"]["reason"], "deadline");
        let out = execute(&a, 1600, deadline(), &|_, _| {
            Ok(json!({"text":"文".repeat(4096)}))
        })
        .unwrap();
        assert!(size(&out) <= 1600);
        assert_eq!(out["steps"]["q"]["reason"], "budget");
    }

    #[test]
    fn ordered_dedup_and_escaped_budget() {
        let count = AtomicUsize::new(0);
        let items: Vec<_> = (0..8)
            .map(|i| {
                let mut args = json!({"patterns":[format!("key{}",i%5)]});
                if i >= 5 {
                    args["regex"] = json!(false);
                }
                json!({"tool":"search_files","args":args})
            })
            .collect();
        let a = json!({"cwd":"C:/demo","items":items});
        let result = parallel(&a, 2048, deadline(), &|_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(json!({"text":"文\n\"\\".repeat(2000)}))
        })
        .unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 5);
        assert_eq!(result["results"][7]["duplicate_of"], 2);
        assert_eq!(result["truncated"], true);
        assert!(size(&result) <= 2048);
    }
}
