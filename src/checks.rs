//! Composite tools only invoke the original guarded primitives.
use crate::guard::{flagged, successful};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

type Reply = Result<Value, String>;
type Call = fn(&str, &Value) -> Reply;

pub fn run(name: &str, a: &Value) -> Reply {
    match name {
        "edit_and_check" => edit(a, crate::runtime::inner),
        "collect_jobs" => collect(a, crate::runtime::inner),
        _ => Err("Unknown check tool".into()),
    }
}

fn fields(a: &Value, names: &[&str]) -> Result<(), String> {
    if !a
        .as_object()
        .is_some_and(|o| o.keys().all(|s| names.contains(&s.as_str())))
    {
        return Err("Unexpected arguments".into());
    }
    Ok(())
}

fn number(a: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
    match a.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("Invalid {key}")),
    }
}

fn line(v: &Value) -> Option<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains(['\0', '\r', '\n']))
}

static LOCAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:python -m unittest [a-zA-Z_]\w*(?:\.[a-zA-Z_]\w*){1,8}",
        r"|(?:python -m )?pytest (?:-q )?[\w./-]+\.py(?:::\w+){0,2}",
        r"|(?:node --test|(?:npx --no-install )?vitest run|npm test --|pnpm test --) [\w./-]+\.(?:js|cjs|mjs|ts|tsx|jsx)",
        r"|cargo test \w+(?:::\w+)*(?: --lib)?",
        r"|go test \./[\w/-]+ -run [A-Za-z_]\w*)\z"
    )).unwrap()
});

fn permitted(command: &str) -> bool {
    if command.len() > 500 || command.contains("..") || !command.is_ascii() {
        return false;
    }
    if command.split_whitespace().any(|arg| {
        arg.starts_with(['/', '\\'])
            || (arg.starts_with('-')
                && !matches!(
                    arg,
                    "-q" | "--lib" | "-run" | "--" | "--test" | "--no-install" | "-m"
                ))
    }) {
        return false;
    }
    if let Some(module) = command.strip_prefix("python -m unittest ") {
        if !module
            .split('.')
            .any(|part| part.starts_with("test_") || part.ends_with("_test"))
        {
            return false;
        }
    }
    LOCAL.is_match(command)
}

// Compare the path as data and rebuild the invocation. Never forward the caller's
// quoting, or allow the operating system to resolve a partial path with spaces.
fn godot_command(command: &str, exe: &str, shell: &str) -> Option<String> {
    static EXE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[A-Za-z]:[\\/][\p{L}\p{N}_./\\ -]+\.exe\z").unwrap());
    static GUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A --headless --path game -s res://addons/gut/gut_cmdln\.gd -gtest=res://tests/(?:unit|integration)/test_[A-Za-z0-9_]+\.gd -gexit\z").unwrap()
    });
    if command.chars().count() > 500 || !EXE.is_match(exe) || exe.contains("..") {
        return None;
    }
    let (program, _) = command.rsplit_once(" --headless ")?;
    let args = &command[program.len()..];
    if !GUT.is_match(args)
        || !(program == exe
            || program == format!("'{exe}'")
            || program == format!("\"{exe}\"")
            || program == format!("& '{exe}'")
            || program == format!("& \"{exe}\""))
    {
        return None;
    }
    match shell {
        "auto" | "powershell" => Some(format!("& '{exe}'{args}")),
        "bash" => Some(format!("'{}'{args}", exe.replace('\\', "/"))),
        _ => None,
    }
}

fn scoped_command(command: &str, cwd: &str, shell: &str) -> Option<String> {
    if permitted(command) {
        return Some(command.to_owned());
    }
    let root = std::env::var("PWSH_POOL_PROJECT_ROOT").ok()?;
    if Path::new(cwd) != Path::new(&root) {
        return None;
    }
    let exe = std::env::var("PWSH_POOL_GODOT").ok()?;
    godot_command(command, &exe, shell)
}

fn validate(a: &Value) -> Result<(u64, u64, String), String> {
    fields(
        a,
        &[
            "cwd",
            "version",
            "edits",
            "command",
            "shell",
            "timeout_s",
            "wait_ms",
            "focus_reason",
        ],
    )?;
    let cwd = line(&a["cwd"]).ok_or("Missing cwd")?;
    let bytes = cwd.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'/' | b'\\')
        || cwd.split(['/', '\\']).any(|s| s == "..")
    {
        return Err("Expected an absolute Windows worktree path".into());
    }
    let version = line(&a["version"]).ok_or("Missing snapshot version")?;
    if version != version.trim() {
        return Err("Use the original snapshot version".into());
    }
    let edits = a["edits"]
        .as_array()
        .filter(|v| (1..=48).contains(&v.len()))
        .ok_or("Expected 1..48 edits")?;
    for e in edits {
        fields(e, &["path", "old", "new"])?;
        let path = line(&e["path"]).ok_or("Missing edit path")?;
        if path.contains([':', '\\']) || path.split('/').any(|s| matches!(s, "" | "." | "..")) {
            return Err("Expected a relative path with forward slashes".into());
        }
        let old = e["old"].as_str().ok_or("Missing old text")?;
        let new = e["new"].as_str().ok_or("Missing new text")?;
        if old == new || old.contains(['\r', '\0']) || new.contains(['\r', '\0']) {
            return Err("Use LF edits with an actual change".into());
        }
    }
    if !matches!(
        a.get("shell").map(Value::as_str),
        None | Some(Some("auto" | "powershell" | "bash"))
    ) {
        return Err("Invalid shell".into());
    }
    if let Some(v) = a.get("focus_reason") {
        if !line(v).is_some_and(|s| s.trim().chars().count() >= 3) {
            return Err("Supply a specific reason for a repeat".into());
        }
    }
    let shell = a["shell"].as_str().unwrap_or("auto");
    let command = line(&a["command"])
        .and_then(|s| scoped_command(s, cwd, shell))
        .ok_or("Only one scoped local test may follow an edit")?;
    Ok((
        number(a, "timeout_s", 90, 1, 3600)?,
        number(a, "wait_ms", 4000, 0, 20000)?,
        command,
    ))
}

fn bad(b: &Value) -> bool {
    b.get("ok").is_some_and(|v| v != true)
        || b["executed"] == false
        || ["error", "skipped", "timed_out", "cancelled", "truncated"]
            .iter()
            .any(|k| flagged(&b[*k]))
}

fn verified(b: &Value, a: &Value) -> bool {
    if bad(b)
        || b["verified"] != true
        || line(&b["receipt"]).is_none()
        || ["preview", "cleanup_failed", "stderr"]
            .iter()
            .any(|k| flagged(&b[*k]))
        || b.get("exit_code").is_some_and(|v| v != 0)
        || b.get("version").is_some_and(|v| v != &a["version"])
    {
        return false;
    }
    let expected: HashSet<_> = a["edits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["path"])
        .collect();
    for key in ["written", "files"] {
        if let Some(v) = b.get(key) {
            let Some(paths) = v.as_array() else {
                return false;
            };
            if key == "files" && paths.iter().any(|f| flagged(&f["error"])) {
                return false;
            }
            let actual: HashSet<_> = paths
                .iter()
                .map(|f| if key == "files" { &f["path"] } else { f })
                .collect();
            if expected != actual {
                return false;
            }
        }
    }
    true
}

fn summary(b: &Value) -> Value {
    let mut out = json!({});
    for k in [
        "exit_code",
        "running",
        "queued",
        "queue_position",
        "queue_reason",
        "memory",
        "reserved_slots",
        "promoted",
        "timed_out",
        "cancelled",
        "truncated",
        "skipped",
        "executed",
        "elapsed_ms",
    ] {
        if let Some(v) = b.get(k) {
            out[k] = v.clone();
        }
    }
    for k in ["stdout", "stderr", "error", "focus"] {
        if let Some(s) = b[k].as_str().filter(|s| !s.is_empty()) {
            let skip = s.chars().count().saturating_sub(1600);
            if skip > 0 {
                out["excerpted"] = json!(true);
            }
            out[k] = Value::String(s.chars().skip(skip).collect());
        }
    }
    out
}

fn status(mut out: Value, state: &str) -> Reply {
    out["status"] = json!(state);
    Ok(out)
}

fn edit(a: &Value, mut call: impl FnMut(&str, &Value) -> Reply) -> Reply {
    let deadline = Instant::now() + Duration::from_secs(30);
    let (timeout, wait, command) = validate(a)?;
    let args = json!({"cwd":a["cwd"],"version":a["version"],"edits":a["edits"]});
    if Instant::now() >= deadline {
        return Ok(json!({"ok":false,"status":"deadline_before_edit","edited":false}));
    }
    let b = match call("batch_edit", &args) {
        Ok(v) => v,
        Err(e) => {
            return Ok(json!({"ok":false,"status":"edit_unknown","edited":null,
            "check_started":false,"error":e.chars().take(300).collect::<String>(),"do_not_retry_edit":true}))
        }
    };
    let confirm = verified(&b, a);
    let cleanup = flagged(&b["cleanup_failed"]);
    let written = confirm || (cleanup && b["verified"] == true && line(&b["receipt"]).is_some());
    let mut out = json!({"ok":false,"edited":written.then_some(true),"verified":written,
        "do_not_retry_edit":true,"check_started":false,"receipt":b["receipt"],
        "written":b.get("written").cloned().unwrap_or_else(||json!([])),
        "files":b.get("files").cloned().unwrap_or_else(||json!([]))});
    if !confirm {
        out["cleanup_failed"] = json!(cleanup);
        out["edit_detail"] = summary(&b);
        if let Some(warning) = b.get("warning") {
            out["warning"] = warning.clone();
        }
        return status(
            out,
            if cleanup {
                "cleanup_failed"
            } else {
                "edit_unconfirmed"
            },
        );
    }

    let mut args = json!({"cwd":a["cwd"],"command":command,"timeout_s":timeout});
    for key in ["shell", "focus_reason"] {
        if let Some(value) = a.get(key) {
            args[key] = value.clone();
        }
    }
    if Instant::now() >= deadline {
        return status(out, "edited_check_not_started");
    }
    let check = (|| -> Reply {
        let test = call("start_long", &args)?;
        let jid = line(&test["job_id"]);
        out["check_started"] = json!((jid.is_some() || test["exit_code"].is_i64()).then_some(true));
        if let Some(id) = jid {
            out["job_id"] = json!(id);
            let left = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            let wait = wait.min(left.saturating_sub(250));
            if test["running"] == true && !bad(&test) && wait > 0 {
                let result = call(
                    "job",
                    &json!({"job_id":id,"action":"status","wait_ms":wait}),
                )?;
                if result.get("job_id").is_some_and(|v| v != id) {
                    return Err("Job id mismatch".into());
                }
                return Ok(result);
            }
        }
        Ok(test)
    })();
    let test = match check {
        Ok(v) => v,
        Err(e) => {
            if out.get("job_id").is_none() && crate::recovery::job_capacity(&e) {
                out["error"] = json!(e);
                return status(out, "check_not_executed");
            }
            out["check_started"] = json!(out.get("job_id").map(|_| true));
            out["error"] = Value::String(e.chars().take(300).collect());
            return status(out, "check_unknown");
        }
    };
    out["check"] = summary(&test);
    if test["executed"] == false {
        out["check_started"] = json!(false);
        return status(out, "check_not_executed");
    }
    if test["running"] == true {
        let pending = out.get("job_id").is_some() && !bad(&test);
        return status(
            out,
            if pending {
                "check_running"
            } else {
                "check_unknown"
            },
        );
    }
    let passed = !bad(&test) && successful(&test);
    out["ok"] = json!(passed);
    status(out, if passed { "checked" } else { "check_failed" })
}

fn unknown(id: &str, reason: &str) -> Value {
    json!({"job_id":id,"status":"unknown","reason":reason,"verified":false})
}

fn decode(id: &str, b: &Value, mut quota: usize) -> Value {
    if !b.is_object() || b.get("job_id").is_some_and(|v| v != id) {
        return unknown(id, "invalid_response");
    }
    let mut row = json!({"job_id":id});
    for k in [
        "receipt_saved",
        "recovered",
        "running",
        "queued",
        "queue_position",
        "queue_reason",
        "memory",
        "reserved_slots",
        "promoted",
        "exit_code",
        "timed_out",
        "cancelled",
        "truncated",
        "skipped",
        "elapsed_ms",
    ] {
        if let Some(v) = b
            .get(k)
            .filter(|v| v.is_number() || v.is_boolean() || v.is_null())
        {
            row[k] = v.clone();
        }
    }
    for k in ["error", "stderr", "stdout"] {
        if let Some(text) = b[k].as_str().filter(|s| !s.is_empty()) {
            let end = text
                .char_indices()
                .nth(quota)
                .map_or(text.len(), |(i, _)| i);
            if end < text.len() {
                row["truncated"] = json!(true);
            }
            if quota > 0 {
                row[k] = json!(&text[..end]);
                quota -= text[..end].chars().count();
            }
        }
    }
    // A collector-side clip must not hide a failure marker in the native output.
    let (state, reason) = if flagged(&b["cancelled"]) {
        ("failed", "cancelled")
    } else if flagged(&b["timed_out"]) {
        ("failed", "timed_out")
    } else if b["executed"] == false {
        ("unknown", "not_executed")
    } else if b["running"] == true && b["ok"] != false && !flagged(&b["error"]) {
        ("running", "")
    } else if b["running"] != true && b["exit_code"].as_i64().is_some_and(|n| n != 0) {
        ("failed", "nonzero_exit")
    } else if b["ok"] == false || flagged(&b["error"]) {
        ("unknown", "status_request_failed")
    } else if b["exit_code"] != 0 {
        ("unknown", "no_exit_code")
    } else if flagged(&b["skipped"]) {
        ("partial", "skipped")
    } else if !flagged(&b["truncated"]) && !successful(b) {
        ("failed", "failure_output")
    } else if flagged(&b["truncated"]) || flagged(&row["truncated"]) {
        ("partial", "output_truncated")
    } else if flagged(&b["stderr"]) {
        ("partial", "diagnostics")
    } else {
        ("completed", "")
    };
    row["status"] = json!(state);
    row["verified"] = json!(state == "completed");
    if matches!(state, "completed" | "partial" | "failed") {
        row["process_succeeded"] =
            json!(b["exit_code"] == 0 && !flagged(&b["cancelled"]) && !flagged(&b["timed_out"]));
    }
    if !reason.is_empty() {
        row["reason"] = json!(reason);
    }
    row
}

fn one(id: &str, deadline: Instant, quota: usize, call: Call) -> Value {
    // Even a zero budget permits a nonblocking snapshot of each remaining job.
    let wait = deadline.saturating_duration_since(Instant::now());
    let args = json!({"job_id":id,"action":"status","wait_ms":wait.as_millis() as u64});
    match call("job", &args) {
        Ok(body) => decode(id, &body, quota),
        Err(error) => {
            let mut row = unknown(id, "status_error");
            row["error"] = Value::String(error.chars().take(quota.min(200)).collect());
            row
        }
    }
}

fn collect(a: &Value, call: Call) -> Reply {
    fields(a, &["job_ids", "wait_ms", "max_parallel", "max_chars"])?;
    let values = a["job_ids"]
        .as_array()
        .filter(|v| (1..=32).contains(&v.len()))
        .ok_or("Expected 1..32 job ids")?;
    let mut ids = Vec::new();
    for v in values {
        let id = v.as_str().ok_or("Invalid job id")?;
        if !(1..=128).contains(&id.len())
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
            || ids.contains(&id)
        {
            return Err("Expected distinct native job ids".into());
        }
        ids.push(id);
    }
    let wait = number(a, "wait_ms", 10000, 0, 120000)?;
    let parallel = number(a, "max_parallel", 2, 1, 2)? as usize;
    let quota = number(a, "max_chars", 12000, 1024, 32768)? as usize / ids.len();
    let start = Instant::now();
    let end = start + Duration::from_millis(wait);
    let mut rows = Vec::with_capacity(ids.len());
    for wave in ids.chunks(parallel) {
        let now = Instant::now();
        let remaining = (ids.len() - rows.len()).div_ceil(parallel);
        let deadline = now + end.saturating_duration_since(now) / remaining as u32;
        if wave.len() == 1 {
            rows.push(one(wave[0], deadline, quota, call));
            continue;
        }
        let token = crate::metrics::capture();
        std::thread::scope(|scope| {
            let other = scope.spawn(move || {
                let _scope = crate::metrics::enter(token);
                one(wave[1], deadline, quota, call)
            });
            rows.push(one(wave[0], deadline, quota, call));
            rows.push(
                other
                    .join()
                    .unwrap_or_else(|_| unknown(wave[1], "status_error")),
            );
        });
    }
    let mut counts = BTreeMap::new();
    for row in &rows {
        *counts
            .entry(row["status"].as_str().unwrap_or("unknown"))
            .or_insert(0usize) += 1;
    }
    let truncated = rows.iter().any(|r| flagged(&r["truncated"]));
    let ok = !counts.contains_key("failed") && !counts.contains_key("unknown");
    let verified = counts.get("completed") == Some(&ids.len());
    Ok(
        json!({"ok":ok,"verified":verified,"jobs":rows,"counts":counts,
        "elapsed_ms":start.elapsed().as_secs_f64()*1000.0,"truncated":truncated}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Value {
        json!({"cwd":"C:/project","version":"snapshot","command":"python -m pytest tests/test_a.py",
            "edits":[{"path":"a.py","old":"1","new":"2"}]})
    }

    fn receipt() -> Value {
        json!({"ok":true,"verified":true,"receipt":"ticket","written":["a.py"],"files":[{"path":"a.py"}]})
    }

    #[test]
    fn godot_path_is_always_one_literal_argument() {
        let exe = r"C:\工具 目录\Godot.exe";
        let args = " --headless --path game -s res://addons/gut/gut_cmdln.gd -gtest=res://tests/unit/test_one.gd -gexit";
        for prefix in [exe.to_owned(), format!("\"{exe}\""), format!("& '{exe}'")] {
            let command = format!("{prefix}{args}");
            assert_eq!(
                godot_command(&command, exe, "auto"),
                Some(format!("& '{exe}'{args}"))
            );
            assert_eq!(
                godot_command(&command, exe, "bash"),
                Some(format!("'C:/工具 目录/Godot.exe'{args}"))
            );
        }
        for path in [
            "godot.exe",
            "C:/a;foo.exe",
            "C:/a'foo.exe",
            "C:/a$foo.exe",
            "C:/a‘foo.exe",
            "C:/../Godot.exe",
        ] {
            assert!(godot_command(&format!("{path}{args}"), path, "powershell").is_none());
        }
        for command in [
            format!("C:/other.exe{args}"),
            format!("{exe}{args}; echo bad"),
            format!("{exe}{args} --extra"),
        ] {
            assert!(godot_command(&command, exe, "auto").is_none());
        }
    }

    #[test]
    fn validate_before_any_edit() {
        for invalid in [
            "npm test",
            "cargo test name && echo ok",
            "pytest ../x.py",
            "pytest -x.py",
            "python -m unittest app.main",
            "node --test /outside.js",
        ] {
            let mut a = request();
            a["command"] = json!(invalid);
            assert!(edit(&a, |_, _| panic!("unexpected write")).is_err());
        }
        for valid in [
            "python -m unittest tests.test_one",
            "cargo test x::case --lib",
            "node --test tests/main.test.js",
            "go test ./pkg -run TestName",
        ] {
            assert!(permitted(valid));
        }
    }

    #[test]
    fn unconfirmed_edit_never_starts_check() {
        for (k, value) in [
            ("verified", json!(false)),
            ("cleanup_failed", json!(true)),
            ("written", json!(["wrong"])),
            ("receipt", json!("")),
            ("preview", json!(true)),
        ] {
            let mut b = receipt();
            b[k] = value;
            let result = edit(&request(), |name, _| {
                assert_eq!(name, "batch_edit");
                Ok(b.clone())
            })
            .unwrap();
            assert_eq!(result["ok"], false);
            assert_eq!(result["do_not_retry_edit"], true);
            assert_eq!(result["edited"] == true, k == "cleanup_failed");
        }
    }

    #[test]
    fn retain_receipt_and_job_after_check() {
        for (answer, expected) in [
            (Ok(json!({"exit_code":0})), "checked"),
            (Ok(json!({"exit_code":0,"truncated":true})), "check_failed"),
            (Ok(json!({"running":true})), "check_running"),
            (Ok(json!({"job_id":"wrong","exit_code":0})), "check_unknown"),
            (Err("timeout".to_owned()), "check_unknown"),
        ] {
            let mut names = Vec::new();
            let result = edit(&request(), |name, args| {
                names.push(name.to_owned());
                match name {
                    "batch_edit" => Ok(receipt()),
                    "start_long" => Ok(json!({"job_id":"j","running":true})),
                    "job" => {
                        assert_eq!(args["job_id"], "j");
                        assert_eq!(args["action"], "status");
                        answer.clone()
                    }
                    _ => panic!("unexpected primitive"),
                }
            })
            .unwrap();
            assert_eq!(names, ["batch_edit", "start_long", "job"]);
            assert_eq!(result["receipt"], "ticket");
            assert_eq!(result["job_id"], "j");
            assert_eq!(result["status"], expected);
        }
    }

    #[test]
    fn v5_job_output_limits_do_not_fail_the_process_or_verify_the_check() {
        let result = collect(
            &json!({"job_ids":["clipped","native","clean"],"max_chars":1024}),
            |_, args| match args["job_id"].as_str().unwrap() {
                "clipped" => Ok(json!({"exit_code":0,"stdout":"图".repeat(600)})),
                "native" => Ok(json!({"exit_code":0,"truncated":true})),
                _ => Ok(json!({"exit_code":0})),
            },
        )
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["verified"], false);
        assert_eq!(result["counts"]["partial"], 2);
        for row in &result["jobs"].as_array().unwrap()[..2] {
            assert_eq!(row["process_succeeded"], true);
            assert_eq!(row["verified"], false);
            assert_eq!(row["reason"], "output_truncated");
        }
        assert_eq!(result["jobs"][2]["verified"], true);
        let bad = json!({"ok":false,"exit_code":1,"truncated":true});
        assert_eq!(decode("x", &bad, 80)["status"], "failed");
    }

    #[test]
    fn v5_job_poll_preserves_queue_and_promotion_and_bounds_the_wait() {
        let result = collect(&json!({"job_ids":["q","p"],"wait_ms":0}), |name, args| {
            assert_eq!(name, "job");
            assert_eq!(args["wait_ms"], 0);
            match args["job_id"].as_str().unwrap() {
                "q" => Ok(json!({"running":true,"queued":true,"queue_position":2})),
                _ => Ok(json!({"running":true,"promoted":true})),
            }
        })
        .unwrap();
        assert_eq!(result["counts"]["running"], 2);
        assert_eq!(result["verified"], false);
        assert_eq!(result["jobs"][0]["queued"], true);
        assert_eq!(result["jobs"][0]["queue_position"], 2);
        assert_eq!(result["jobs"][1]["promoted"], true);
        let args = json!({"job_ids":["a","b"],"wait_ms":120000,"max_parallel":1});
        collect(&args, |_, a| {
            let max = if a["job_id"] == "a" { 60000 } else { 120000 };
            assert!(a["wait_ms"].as_u64().unwrap() <= max);
            Ok(json!({"running":true}))
        })
        .unwrap();
        assert!(collect(&json!({"job_ids":["a"],"wait_ms":120001}), |_, _| panic!()).is_err());
    }

    #[test]
    fn collect_preserves_order_and_unicode_quotas() {
        assert!(collect(&json!({"job_ids":["a","a"]}), |_, _| panic!()).is_err());
        let result = collect(
            &json!({"job_ids":["a","b","c","d"],"max_chars":1024}),
            |name, args| {
                assert_eq!(name, "job");
                assert_eq!(args["action"], "status");
                match args["job_id"].as_str().unwrap() {
                    "a" => Ok(json!({"exit_code":0,"stdout":"图".repeat(800)})),
                    "b" => Ok(json!({"running":true})),
                    "c" => Ok(json!({"exit_code":1})),
                    _ => Err("unknown".into()),
                }
            },
        )
        .unwrap();
        let rows = result["jobs"].as_array().unwrap();
        assert_eq!(rows[0]["stdout"].as_str().unwrap().chars().count(), 256);
        let states: Vec<_> = rows.iter().map(|r| r["status"].as_str().unwrap()).collect();
        assert_eq!(states, ["partial", "running", "failed", "unknown"]);
        assert_eq!(result["ok"], false);
    }
}
