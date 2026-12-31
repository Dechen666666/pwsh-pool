//! Advisory only. Never grant a capability, change an exit code or certify a check.
use serde_json::{json, Value};

fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn needs_suite(a: &Value) -> bool {
    a["focus_reason"].is_null() && a["command"].as_str().is_some_and(crate::finish::full)
}

/// Invoked by PreToolUse. Never includes paths, arguments, command or output text.
pub fn before(tool: &str, args: &Value) -> Option<String> {
    let note = match tool {
        "read_files" | "inspect_files" | "search_files"
            if args["focus_reason"].is_null() && crate::finish::broad(args) =>
        {
            "先确认缺少哪条证据。已有版本和命中片段足够时复用，否则只读影响决定的范围。"
        }
        "run_short" | "start_long" | "edit_and_check" if needs_suite(args) => {
            "核对本次全测覆盖的缺口和输入变化。保留项目必测与终验，只省略未变化且已验证的重复项。"
        }
        "run_batch" if rows(&args["commands"]).iter().any(needs_suite) => {
            "批次含全测。按命令核对输入和已通过项，保留必要验证，已有任务按原 ID 收取。"
        }
        "edit_snapshot" | "batch_edit" | "edit_and_check" => {
            let items = if tool == "edit_snapshot" {
                rows(&args["files"])
            } else {
                rows(&args["edits"])
            };
            if items
                .iter()
                .filter_map(|r| r["path"].as_str())
                .any(|path| crate::policy::validate(path).is_err())
            {
                "目标可能不受支持或受保护。先用 edit op=preflight 分类，受保护项停止，不绕过权限。"
            } else if items.len() > 1 && args["preview"] != true {
                "批量修改前核对已有 editability 和版本。缺少判据才预检，混合换行或不支持项不要混入。"
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(note.into())
}

type Hint = (&'static str, &'static str);

fn edit_hint(error: &str) -> Option<Hint> {
    let hint = match error {
        "expected supported source relative to Git root using /" => (
            "UNSUPPORTED_FILE",
            "用 edit op=preflight 检查文件类型和路径。JSON、.gitignore 不属源码编辑范围，先确认适用工具与授权。",
        ),
        "protected configuration" | "protected tool instructions" | "excluded path" => (
            "PROTECTED_CONFIG",
            "停止处理受限目标，不换通道。只继续独立且已获授权的部分。",
        ),
        "mixed or unsupported line endings" => (
            "MIXED_EOL",
            "核对实际写入状态，用已有 editability 或 preflight 定位混合换行项。保留原字节，不自动转换。",
        ),
        s if s.starts_with("version conflict:")
            || s.starts_with("creation conflict:")
            || s.starts_with("no snapshot on this connection")
            || s.starts_with("snapshot missing, in use or expired")
            || s.starts_with("branch or worktree changed")
            || s.starts_with("branch or revision changed")
            || s.contains("target outside snapshot") =>
        {
            (
                "STALE_VERSION",
                "核对已写入范围与协作归属，只为需重做的目标重新取得版本，不直接重交。",
            )
        }
        s if s.starts_with("expected one exact old fragment")
            || s.starts_with("invalid ")
            || s.starts_with("expected ") =>
        {
            ("INVALID_ARGUMENT", "核对参数、相对路径与唯一原文，只修正错误项。")
        }
        _ => return None,
    };
    Some(hint)
}

fn failure(v: &Value) -> bool {
    v["ok"] == false
        || v["executed"] == false
        || v["error"].is_string()
        || v["exit_code"].as_i64().is_some_and(|n| n != 0)
        || matches!(v["status"].as_str(), Some("failed" | "blocked" | "denied"))
}

fn diagnose(tool: &str, b: &Value) -> Option<Hint> {
    if !failure(b) || b["running"] == true {
        return None;
    }
    let category = b["guidance"]["category"].as_str().unwrap_or_default();
    let error = b["error"].as_str().unwrap_or_default();
    if category == "permission" || b["permission_denied"] == true || b["status"] == "denied" {
        return Some((
            "PERMISSION_DENIED",
            "实际权限拒绝，停止该操作，不重试或切换通道。",
        ));
    }
    let focus = b["focus"].as_str().unwrap_or_default();
    if b["previous_check"]["exit_code"] == 0 || focus.starts_with("A matching check exited") {
        return Some((
            "VERIFICATION_REQUIRED",
            "本次未执行。仅当输入、环境和覆盖范围仍匹配时复用历史结果。必测、终验或独立复核按需填写 focus_reason 后实测。",
        ));
    }
    if focus.starts_with("A matching check is running") {
        return Some((
            "VERIFICATION_REQUIRED",
            "同一检查正在运行。收取原任务或向负责人取证，先做独立工作，不能据此报通过。",
        ));
    }
    if focus.starts_with("This connection already returned") {
        return Some((
            "READ_BUDGET",
            "片段未变，复用已有内容。补缺或独立复核时按需要填写 focus_reason。",
        ));
    }
    if b["status"] == "checkpoint_required" {
        return Some(
            if matches!(tool, "run_short" | "start_long" | "run_batch") {
                (
                    "VERIFICATION_REQUIRED",
                    "命令未执行。核对缺口，必测或终验按命令填写 focus_reason 后实际验证。",
                )
            } else {
                ("READ_BUDGET", "先复用已有证据，缺口用精确片段、context_pack 或限量搜索补齐。必要复核遵循 checkpoint。")
            },
        );
    }
    if error.starts_with("PWSH_POOL_ROUTE:") || error.contains("use a versioned edit") {
        return Some((
            "ROUTE_REQUIRED",
            "本次未执行。按路由使用指定工具，等待收取原任务，真实权限拒绝须停止。",
        ));
    }
    if matches!(
        tool,
        "edit_snapshot" | "batch_edit" | "edit_and_check" | "preflight"
    ) {
        if b["check"]["exit_code"].as_i64().is_some_and(|n| n != 0) {
            return Some((
                "REAL_FAILURE",
                "保留编辑回执，核对验证失败原因。只重做需要的检查，不重交编辑。",
            ));
        }
        if b["committed"] == true || b["receipt"].is_string() || b["cleanup_failed"] == true {
            return Some((
                "VERIFICATION_REQUIRED",
                "保留原回执并核实已提交内容，仅处理未完成检查或清理异常，不重交编辑。",
            ));
        }
        let detail = &b["edit_detail"];
        let reason = b["error"]
            .as_str()
            .or_else(|| b["stderr"].as_str())
            .or_else(|| detail["error"].as_str())
            .or_else(|| detail["stderr"].as_str())
            .unwrap_or_default();
        if let Some(hint) = edit_hint(reason) {
            return Some(hint);
        }
    }
    if error.starts_with("Invalid tool arguments")
        || error.starts_with("cwd must ")
        || error.starts_with("commands[")
        || category == "invalid_arguments"
    {
        return Some((
            "INVALID_ARGUMENT",
            "按所选 op 核对字段、范围和必填项，只修正有问题的参数。",
        ));
    }
    if matches!(tool, "run_batch" | "collect_jobs")
        && (b["results"].is_array() || b["jobs"].is_array())
    {
        return Some((
            "BATCH_FAILURE",
            "保留已完成结果，等待原有任务。只诊断失败项，不重交整批。",
        ));
    }
    if b["executed"] == false || b["verified"] == false && b["status"] == "unknown" {
        return Some((
            "VERIFICATION_REQUIRED",
            "执行或验证尚未确认。核对原任务状态和缺失证据，不能据此报通过。",
        ));
    }
    Some((
        "REAL_FAILURE",
        "核对首个错误、退出状态和实际影响。先定位原因，再决定是否重试。",
    ))
}

pub fn annotate(tool: &str, args: &Value, body: &mut Value) {
    if !body.is_object() {
        return;
    }
    let children = match tool {
        "run_batch" => Some(("results", "run_short")),
        "collect_jobs" => Some(("jobs", "job")),
        _ => None,
    };
    if let Some((key, name)) = children {
        if let Some(items) = body.get_mut(key).and_then(Value::as_array_mut) {
            for row in items {
                annotate(name, &Value::Null, row);
            }
        }
    }
    if tool == "edit_and_check" {
        if let Some(check) = body.get_mut("check") {
            annotate("run_short", &Value::Null, check);
        }
    }
    if let Some((code, next)) = diagnose(tool, body) {
        let repeated =
            body["guidance"]["repeated"] == true || body["failure_diagnosis"]["repeated"] == true;
        body["diagnosis"] = json!({"code":code,"next":next,"repeated":repeated});
        if repeated {
            body["diagnosis"]["retry"] =
                json!("同类失败已出现，先取得新证据或修正条件，避免原样重试。");
        }
    } else if tool == "task_state"
        && args["action"] == "get"
        && !rows(&body["closeout"]["reusable_checks"]).is_empty()
    {
        body["reuse_hint"] =
            json!("只复用指纹仍有效、环境未变的 reusable_checks，逐项补齐 missing_required。");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_evidence_does_not_grant_success() {
        let mut b = json!({"ready":false,"closeout":{"reusable_checks":["ok"],"missing_required":["left"]}});
        annotate("task_state", &json!({"action":"get"}), &mut b);
        assert!(b["reuse_hint"].is_string());
        assert_eq!(b["ready"], false);
        assert!(b.get("diagnosis").is_none());
    }

    #[test]
    fn hints_only_when_scope_requires_review() {
        assert!(before("run_short", &json!({"command":"cargo test"})).is_some());
        assert!(before("run_short", &json!({"command":"cargo test targeted"})).is_none());
        assert!(before(
            "read_files",
            &json!({"files":[{"path":"x.rs","start":2,"end":8}]})
        )
        .is_none());
        assert!(before("search_files", &json!({"patterns":["x"],"max_hits":60})).is_some());
    }

    #[test]
    fn diagnose_only_failures_and_keep_receipts() {
        let mut receipt = json!({"ok":false,"receipt":"keep","check":{"exit_code":7}});
        annotate("edit_and_check", &Value::Null, &mut receipt);
        assert_eq!(receipt["receipt"], "keep");
        assert_eq!(receipt["diagnosis"]["code"], "REAL_FAILURE");
        assert_eq!(receipt["check"]["diagnosis"]["code"], "REAL_FAILURE");
        let mut job = json!({"running":true,"exit_code":null});
        annotate("job", &Value::Null, &mut job);
        assert!(job.get("diagnosis").is_none());
        let mut prior = json!({"executed":false,"previous_check":{"exit_code":0}});
        annotate("run_short", &Value::Null, &mut prior);
        assert_eq!(prior["diagnosis"]["code"], "VERIFICATION_REQUIRED");
        assert_eq!(prior["executed"], false);
        let mut edit =
            json!({"ok":false,"edit_detail":{"stderr":"mixed or unsupported line endings"}});
        annotate("edit_and_check", &Value::Null, &mut edit);
        assert_eq!(edit["diagnosis"]["code"], "MIXED_EOL");
    }

    #[test]
    fn distinguish_real_execution_from_control_errors() {
        let mut command =
            json!({"status":"failed","exit_code":1,"stderr":"protected configuration"});
        annotate("run_short", &Value::Null, &mut command);
        assert_eq!(command["diagnosis"]["code"], "REAL_FAILURE");
        let mut edit = json!({"ok":false,"stderr":"protected configuration"});
        annotate("edit_snapshot", &Value::Null, &mut edit);
        assert_eq!(edit["diagnosis"]["code"], "PROTECTED_CONFIG");
        let mut read = json!({"ok":false,"executed":false,"status":"checkpoint_required"});
        annotate("read_files", &Value::Null, &mut read);
        assert_eq!(read["diagnosis"]["code"], "READ_BUDGET");
    }
}
