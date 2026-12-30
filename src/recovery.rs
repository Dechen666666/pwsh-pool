//! Classify results without running commands or retaining their payloads.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::Mutex;

const VERIFY: &str = "Keep the receipt and verify actual effects. Do not replay the edit.";
const WAIT: &str = "Inspect the existing job ID on this connection. Do not launch another job.";
const CHECK: &str = "Keep the edit receipt and inspect only the check. Do not reapply the edit.";

fn outcome(status: &str, category: &str, action: &str) -> Value {
    json!({"status":status, "category":category, "next_action":action, "retryable":false})
}

fn present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn any(body: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| present(&body[*key]))
}

fn partial(body: &Value) -> bool {
    any(body, &["truncated", "skipped", "partial", "excerpted"])
        || body["coverage"]["complete"] == false
        || body["files"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| any(row, &["error", "truncated"])))
}

fn diagnostic(body: &Value) -> String {
    let mut detail = String::new();
    for row in [body, &body["edit_detail"]] {
        for key in ["error", "stderr", "reason", "code", "category"] {
            if let Some(s) = row[key].as_str() {
                detail.extend(s.chars().take(768));
                detail.push(' ');
            }
        }
    }
    detail.make_ascii_lowercase();
    detail
}

fn denied(detail: &str) -> bool {
    [
        "permission denied",
        "access denied",
        "access is denied",
        "forbidden",
        "excluded path",
        "not authorized",
        "unauthorized",
        "operation not permitted",
        "permission_denied",
        "access_denied",
        "permissionerror",
        "unauthorised",
        "权限被拒绝",
        "拒绝访问",
        "权限不足",
        "无权限",
        "权限拒绝",
    ]
    .iter()
    .any(|phrase| detail.contains(*phrase))
}

pub(crate) fn job_capacity(message: &str) -> bool {
    matches!(
        message.trim(),
        "Job table full" | "Job queue full" | "Two long jobs already running"
    )
}

fn truncated_output() -> Value {
    outcome(
        "partial",
        "output_truncated",
        "Exit was zero but output is incomplete. Inspect the existing job or log before claiming success. Do not rerun the command.",
    )
}

fn jobs(body: &Value) -> Option<Value> {
    let rows = body["jobs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if rows.is_empty()
        || rows
            .iter()
            .any(|row| matches!(row["status"].as_str(), None | Some("unknown")))
    {
        return Some(outcome("unknown", "job_status", WAIT));
    }
    if rows.iter().all(|row| row["status"] == "running") {
        let category = if rows.iter().any(|row| row["queued"] == true) {
            "jobs_queued"
        } else if rows.iter().any(|row| row["promoted"] == true) {
            "jobs_promoted"
        } else {
            "jobs_running"
        };
        return Some(outcome("running", category, WAIT));
    }
    if rows.iter().any(|row| present(&row["truncated"]))
        && rows.iter().all(|row| {
            row["exit_code"] == 0
                && (row["status"] == "completed"
                    || (row["status"] == "partial" && present(&row["truncated"])))
                && !any(row, &["error", "timed_out", "cancelled", "skipped"])
        })
    {
        return Some(truncated_output());
    }
    if rows.iter().all(|row| row["status"] == "failed") {
        return Some(outcome(
            "failed",
            "jobs_failed",
            "Inspect failed jobs without restarting the batch.",
        ));
    }
    if rows.iter().any(|row| {
        row["status"] != "completed"
            || partial(row)
            || row.get("exit_code").is_some_and(|code| code != 0)
            || any(row, &["error", "stderr", "cancelled", "timed_out"])
    }) {
        return Some(outcome(
            "partial",
            "mixed_jobs",
            "Reuse completed results and inspect only unresolved job IDs.",
        ));
    }
    None
}

fn write_result(name: &str, body: &Value, status: &str, detail: &str, receipt: bool) -> Value {
    if any(body, &["timed_out", "cancelled"])
        || matches!(status, "timeout" | "timed_out" | "cancelled")
    {
        return outcome("unknown", "unconfirmed_edit", VERIFY);
    }
    if body["preview"] == true && !receipt && body["ok"] == true && !present(&body["error"]) {
        return outcome(
            "completed",
            "preview",
            "Preview only. No edit was confirmed.",
        );
    }
    if ["stale", "version mismatch", "conflict", "过期", "冲突"]
        .iter()
        .any(|p| detail.contains(*p))
    {
        return outcome(
            "blocked",
            "conflict",
            "Reconcile ownership and version before a new edit.",
        );
    }
    if !receipt || body["verified"] != true || matches!(status, "edit_unknown" | "edit_unconfirmed")
    {
        return outcome("unknown", "unconfirmed_edit", VERIFY);
    }
    if name == "edit_and_check" {
        match status {
            "check_not_executed" if body["error"].as_str().is_some_and(job_capacity) => {
                return outcome(
                    "partial",
                    "job_capacity",
                    &format!("Collect outstanding jobs before the pending check. {CHECK}"),
                )
            }
            "check_running" => {
                return outcome("running", "check_running", &format!("{WAIT} {CHECK}"))
            }
            "check_failed" => return outcome("failed", "check_failed", CHECK),
            "checked" if classify("job", &body["check"])["status"] == "passed" => {}
            _ => return outcome("partial", "check_incomplete", CHECK),
        }
    }
    if body["ok"] != true
        || partial(body)
        || any(body, &["error", "stderr", "isError"])
        || body.get("exit_code").is_some_and(|code| code != 0)
    {
        return outcome("partial", "write_warning", VERIFY);
    }
    if name == "edit_and_check" {
        outcome(
            "passed",
            "checked",
            "Reuse the verified receipt and scoped check.",
        )
    } else {
        outcome(
            "completed",
            "verified",
            "Reuse the receipt and verify affected behavior.",
        )
    }
}

pub fn classify(tool: &str, body: &Value) -> Value {
    if tool.trim().is_empty() || !body.is_object() {
        return outcome(
            "unknown",
            "invalid_result",
            "Check the tool name and result object.",
        );
    }
    let name = tool.rsplit("__").next().unwrap_or(tool);
    let name = name.rsplit('.').next().unwrap_or(name);
    let status = match body.get("status") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return outcome("unknown", "invalid_status", "Inspect the original result."),
    };
    let detail = diagnostic(body);
    let receipt = any(body, &["receipt", "committed", "edited"]);
    if present(&body["cleanup_failed"]) || status == "cleanup_failed" {
        return outcome(
            if receipt { "partial" } else { "unknown" },
            "cleanup_failed",
            "Keep the receipt and inspect the cleanup log. Never replay a possible commit.",
        );
    }
    if present(&body["permission_denied"])
        || matches!(status, "permission_denied" | "denied" | "forbidden")
        || denied(&detail)
    {
        return outcome(
            "blocked",
            "permission",
            "Stop. Do not bypass permissions or switch channels.",
        );
    }
    if matches!(name, "start_long" | "run_short" | "job")
        && body["error"].as_str().is_some_and(job_capacity)
    {
        return outcome(
            "blocked",
            "job_capacity",
            "Collect outstanding jobs on this connection. Do not resubmit while the queue is full.",
        );
    }
    if body["executed"] == false
        || present(&body["blocked"])
        || matches!(status, "blocked" | "not_executed")
    {
        return outcome(
            "blocked",
            "not_executed",
            "Check why execution was blocked and review existing evidence.",
        );
    }
    if matches!(name, "batch_edit" | "edit_and_check") {
        return write_result(name, body, status, &detail, receipt);
    }
    if present(&body["do_not_retry_edit"]) {
        return outcome("unknown", "unconfirmed_edit", VERIFY);
    }
    if name == "run_batch" && body["results"].is_array() {
        if body["ok"] == false || status == "failed" {
            return outcome(
                "failed",
                "batch_failure",
                "Check each result. Collect existing job IDs and never replay the batch.",
            );
        }
        if status == "running" {
            return outcome(
                "running",
                "batch_running",
                "Collect only unfinished results by job ID. Do not resubmit.",
            );
        }
        if partial(body) || status == "partial" {
            return outcome(
                "partial",
                "batch_output",
                "Read missing output by job ID. Keep successful results.",
            );
        }
    }
    if name == "cancel_job" && body["cancelled"] == true && body["running"] == false {
        return outcome(
            "completed",
            "cancellation_confirmed",
            "Cancellation confirmed. Check for any earlier effects of the command.",
        );
    }
    if present(&body["cancelled"]) || status == "cancelled" {
        return outcome(
            "failed",
            "cancelled",
            "Respect cancellation and check existing effects.",
        );
    }
    if name == "wait_for" && !any(body, &["error", "isError"]) {
        if body["matched"] == false && body["timed_out"] == true {
            return outcome(
                "unknown",
                "wait_expired",
                "No condition matched before the deadline. Check the existing target without restarting it.",
            );
        }
        if body["event"] == "job" && body["matched"] == true {
            if body["job_timed_out"] == true {
                return outcome("failed", "job_timeout", WAIT);
            }
            if body["exit_code"].is_null() {
                return outcome("unknown", "missing_exit", WAIT);
            }
        }
    }
    if present(&body["timed_out"]) || matches!(status, "timeout" | "timed_out") {
        let mut result = outcome(
            "failed",
            "timeout",
            "Check effects and outstanding jobs before proceeding.",
        );
        result["retryable"] = json!(matches!(
            name,
            "read_files"
                | "inspect_files"
                | "search_files"
                | "context_pack"
                | "graph_lookup"
                | "parallel_batch"
                | "get_symbols_overview"
                | "edit_snapshot"
        ));
        return result;
    }
    // A log page is a read. The job may still be running or may have failed.
    if name == "job"
        && body["action"] == "log"
        && body["text"].is_string()
        && body["next_offset"].is_u64()
        && body["ok"] != false
        && !any(body, &["error", "isError"])
    {
        if partial(body) || present(&body["upstream_truncated"]) {
            return outcome(
                "partial",
                "log_incomplete",
                "Some output was lost. Inspect retained pages and the original job status.",
            );
        }
        return outcome(
            "completed",
            "log_page",
            "Use next_offset for more output. Check status separately for the exit code.",
        );
    }
    if body["running"] == true || status == "running" {
        let category = if body["queued"] == true {
            "job_queued"
        } else if body["promoted"] == true {
            "job_promoted"
        } else {
            "running"
        };
        return outcome("running", category, WAIT);
    }
    if name == "collect_jobs" {
        if let Some(result) = jobs(body) {
            return result;
        }
    }
    let code = &body["exit_code"];
    if !code.is_null() && !code.is_i64() && !code.is_u64() {
        return outcome(
            "unknown",
            "invalid_exit",
            "Check the actual process result.",
        );
    }
    if (!code.is_null() && code != 0)
        || any(body, &["error", "isError"])
        || matches!(status, "failed" | "error")
    {
        return outcome(
            "failed",
            "execution_error",
            "Diagnose the failure before changing inputs or strategy.",
        );
    }
    if status == "unknown" {
        return outcome(
            "unknown",
            "unconfirmed",
            "Verify this result before further action.",
        );
    }
    if matches!(name, "job" | "start_long" | "run_short")
        && code == 0
        && present(&body["truncated"])
        && !present(&body["skipped"])
    {
        return truncated_output();
    }
    if partial(body) || matches!(status, "partial" | "incomplete") {
        return outcome(
            "partial",
            "incomplete",
            "Reuse existing evidence and request only the missing scope.",
        );
    }
    if body["ok"] == false {
        return outcome(
            "failed",
            "unsuccessful",
            "Inspect the failure before another attempt.",
        );
    }
    let shell = matches!(name, "run_short" | "start_long" | "job");
    if shell && code.is_null() {
        return outcome("unknown", "missing_exit", WAIT);
    }
    if present(&body["stderr"]) {
        return outcome(
            "partial",
            "diagnostics",
            "Review stderr before claiming success.",
        );
    }
    if shell {
        return outcome("passed", "zero_exit", "Confirm the intended checks ran.");
    }
    if code == 0
        || body["ok"] == true
        || matches!(status, "ok" | "completed" | "passed")
        || (name == "graph_lookup" && body["nodes"].is_array())
    {
        return outcome(
            "completed",
            "completed",
            "Reuse the result within its scope.",
        );
    }
    outcome(
        "unknown",
        "missing_evidence",
        "Inspect existing results for completion evidence.",
    )
}

// Each stdio connection has its own process. Retain only 16 outcome fingerprints.
type History = VecDeque<[u8; 16]>;

fn record(history: &mut History, signature: [u8; 16]) -> bool {
    let repeated = history.contains(&signature);
    if history.len() == 16 {
        history.pop_front();
    }
    history.push_back(signature);
    repeated
}

pub fn advise(tool: &str, body: &Value, revision: &str) -> Value {
    static HISTORY: Mutex<History> = Mutex::new(VecDeque::new());
    let mut result = classify(tool, body);
    let mut repeated = false;
    if matches!(
        result["status"].as_str(),
        Some("blocked" | "unknown" | "failed" | "partial")
    ) {
        let fields = json!([
            tool,
            revision,
            result["category"],
            body["exit_code"].as_i64()
        ]);
        let digest = Sha256::digest(fields.to_string().as_bytes());
        let mut signature = [0; 16];
        signature.copy_from_slice(&digest[..16]);
        let mut history = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
        repeated = record(&mut history, signature);
    }
    if repeated {
        result["retryable"] = json!(false);
        let next = result["next_action"].as_str().unwrap_or_default();
        result["next_action"] = json!(format!(
            "Repeated outcome at this revision. Stop unchanged attempts. {next}"
        ));
    }
    result["repeated"] = json!(repeated);
    result["stop_retry"] = json!(result["retryable"] != true);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_replays_a_write_after_ambiguous_results() {
        let edit = json!({"ok":true, "receipt":"ticket", "verified":true});
        assert_eq!(
            classify("mcp__pwsh_pool__batch_edit", &edit)["status"],
            "completed"
        );
        for (key, value, status) in [
            ("cleanup_failed", json!(true), "partial"),
            ("truncated", json!(true), "partial"),
            ("verified", json!(false), "unknown"),
            ("receipt", Value::Null, "unknown"),
            ("timed_out", json!(true), "unknown"),
            ("error", json!("stale version"), "blocked"),
        ] {
            let mut body = edit.clone();
            body[key] = value;
            let result = classify("batch_edit", &body);
            assert_eq!(result["status"], status);
            assert_eq!(result["retryable"], false);
        }
        let mut body = edit;
        body["do_not_retry_edit"] = json!(true);
        for (check, status) in [
            ("check_running", "running"),
            ("check_failed", "failed"),
            ("check_unknown", "partial"),
            ("checked", "partial"),
        ] {
            body["status"] = json!(check);
            assert_eq!(classify("edit_and_check", &body)["status"], status);
        }
        body["check"] = json!({"exit_code":0});
        assert_eq!(classify("edit_and_check", &body)["status"], "passed");
        body["check"]["exit_code"] = json!(2);
        assert_eq!(classify("edit_and_check", &body)["status"], "partial");
    }

    #[test]
    fn handles_process_status_and_incomplete_reads() {
        for (tool, body, status) in [
            ("job", json!({"running":true,"exit_code":null}), "running"),
            ("job", json!({"running":false}), "unknown"),
            ("job", json!({"exit_code":false}), "unknown"),
            ("job", json!({"exit_code":0}), "passed"),
            ("job", json!({"exit_code":0,"cancelled":true}), "failed"),
            (
                "run_short",
                json!({"exit_code":0,"executed":false}),
                "blocked",
            ),
            (
                "run_short",
                json!({"exit_code":0,"stderr":"warning"}),
                "partial",
            ),
            (
                "read_files",
                json!({"error":"Access is denied","timed_out":true}),
                "blocked",
            ),
            (
                "read_files",
                json!({"exit_code":0,"files":[{"error":"missing"}]}),
                "partial",
            ),
            (
                "context_pack",
                json!({"ok":true,"coverage":{"complete":false}}),
                "partial",
            ),
            ("graph_lookup", json!({"nodes":[]}), "completed"),
            (
                "parallel_batch",
                json!({"ok":false,"status":"partial"}),
                "partial",
            ),
            (
                "collect_jobs",
                json!({"ok":false,"jobs":[{"status":"running"}]}),
                "running",
            ),
            (
                "collect_jobs",
                json!({"jobs":[{"status":"failed"},{"status":"running"}]}),
                "partial",
            ),
            (
                "collect_jobs",
                json!({"ok":true,"jobs":[{"status":"completed"}]}),
                "completed",
            ),
        ] {
            assert_eq!(classify(tool, &body)["status"], status, "{tool} {body}");
        }
    }

    #[test]
    fn v5_job_guidance_keeps_existing_jobs_and_identifies_capacity() {
        let queued = json!({"running":true,"queued":true,"queue_position":1});
        let promoted = json!({"running":true,"promoted":true});
        assert_eq!(classify("job", &queued)["category"], "job_queued");
        assert_eq!(classify("run_short", &promoted)["category"], "job_promoted");
        let full = json!({"ok":false,"error":"Job table full"});
        let result = classify("start_long", &full);
        assert_eq!(result["status"], "blocked");
        assert_eq!(result["category"], "job_capacity");
        assert_eq!(result["retryable"], false);
        let rows = json!({"ok":true,"truncated":true,
            "jobs":[{"status":"partial","exit_code":0,"truncated":true}]});
        let result = classify("collect_jobs", &rows);
        assert_eq!(result["status"], "partial");
        assert_eq!(result["category"], "output_truncated");
    }

    #[test]
    fn v5_job_log_read_does_not_claim_the_process_passed() {
        for running in [true, false] {
            let mut page = json!({"action":"log","running":running,"text":"log",
                "next_offset":3,"has_more":true});
            assert_eq!(classify("job", &page)["status"], "completed");
            for key in ["upstream_truncated", "truncated"] {
                page[key] = json!(true);
                assert_eq!(classify("job", &page)["status"], "partial");
                page[key] = json!(false);
            }
        }
    }

    #[test]
    fn batch_failure_preserves_inflight_work_and_cancel_is_a_request() {
        let mixed = json!({"ok":false,"status":"failed","results":[
            {"exit_code":1},{"running":true,"job_id":"in-flight"}
        ]});
        let failure = classify("run_batch", &mixed);
        assert_eq!(failure["category"], "batch_failure");
        let cancelled = json!({"cancelled":true,"running":false,"exit_code":-1});
        assert_eq!(classify("cancel_job", &cancelled)["status"], "completed");
        assert_eq!(classify("job", &cancelled)["status"], "failed");
    }

    #[test]
    fn v5_job_wait_expiry_is_distinct_from_job_failure() {
        let timeout = json!({"ok":false,"timed_out":true,"matched":false,"event":null});
        let result = classify("wait_for", &timeout);
        assert_eq!(result["status"], "unknown");
        assert_eq!(result["category"], "wait_expired");
        let mut hit = json!({"ok":true,"matched":true,"event":"file"});
        assert_eq!(classify("wait_for", &hit)["status"], "completed");
        hit["event"] = json!("job");
        assert_eq!(classify("wait_for", &hit)["status"], "unknown");
        hit["exit_code"] = json!(0);
        assert_eq!(classify("wait_for", &hit)["status"], "completed");
        hit["exit_code"] = json!(1);
        assert_eq!(classify("wait_for", &hit)["status"], "failed");
        hit["job_timed_out"] = json!(true);
        assert_eq!(classify("wait_for", &hit)["category"], "job_timeout");
    }

    #[test]
    fn repeated_read_timeout_stops_only_for_the_same_revision() {
        let body = json!({"timed_out":true,"error":"fixture payload"});
        let first = advise("search_files", &body, "fixture revision a");
        assert_eq!(first["retryable"], true);
        assert!(!first.to_string().contains("fixture"));
        let again = advise("search_files", &body, "fixture revision a");
        assert_eq!(again["repeated"], true);
        assert_eq!(again["stop_retry"], true);
        assert_eq!(
            advise("search_files", &body, "fixture revision b")["repeated"],
            false
        );
        let mut history = History::new();
        for n in 0..30 {
            assert!(!record(&mut history, [n; 16]));
        }
        assert_eq!(history.len(), 16);
        assert!(!record(&mut history, [0; 16]));
    }
}
