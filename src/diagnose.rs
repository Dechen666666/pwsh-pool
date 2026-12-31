//! Short-lived per-connection failure history. No commands, paths or logs are retained.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Digest32 = [u8; 32];

#[derive(Clone, Copy)]
struct Finding {
    category: &'static str,
    next: &'static str,
    signature: Digest32,
    count: usize,
}

impl Finding {
    fn describe(self) -> Value {
        let repeated = self.count > 1;
        let action = if repeated {
            format!(
                "相同条件连续失败 {} 次，先停止原样重试。{} 改变条件后再做必要验证。",
                self.count, self.next
            )
        } else {
            self.next.to_owned()
        };
        json!({"category":self.category,"consecutive":self.count,"repeated":repeated,
            "stop_unchanged_retry":repeated,"next_action":action})
    }
}

fn finding(row: &Value) -> Finding {
    let err = row["stderr"].as_str().unwrap_or_default();
    let out = row["stdout"].as_str().unwrap_or_default();
    let message = format!("{err}\n{out}").to_ascii_lowercase();
    let has = |terms: &[&str]| terms.iter().any(|s| message.contains(s));
    let (category, next) = if row["timed_out"] == true {
        (
            "timeout",
            "检查最后进度、阻塞点和进程状态，区分命令超时与等待到期。",
        )
    } else if has(&[
        "memoryerror",
        "out of memory",
        "bad_alloc",
        "cannot allocate memory",
        "paging file is too small",
        "内存不足",
        "页面文件太小",
    ]) {
        (
            "memory_pressure",
            "先检查可用物理内存与提交余量，降低重任务并发，只释放自己的空闲实例。",
        )
    } else if has(&[
        "not licensed",
        "license checkout failed",
        "license error",
        "许可证不可用",
    ]) {
        (
            "license",
            "核对当前模块的许可和可用席位，保留许可错误，不要反复启动。",
        )
    } else if has(&[
        "dll load failed",
        "could not load library",
        "the user library",
        "modulenotfounderror",
        "error while loading shared libraries",
        "找不到指定的模块",
    ]) {
        (
            "dependency",
            "核对依赖版本、位数和子进程搜索路径，先用最小加载测试验证。",
        )
    } else if has(&[
        "rpc server is unavailable",
        "rpc 服务器不可用",
        "0x800706ba",
        "0xc0000005",
        "access violation",
        "segmentation fault",
        "服务器出现意外情况",
    ]) {
        (
            "process_crash",
            "重启前记录进程退出码、崩溃模块、转储和应用日志，先分离环境与输入因素。",
        )
    } else if has(&[
        "filenotfounderror",
        "file does not exist",
        "no such file or directory",
        "找不到指定的文件",
    ]) {
        (
            "missing_file",
            "检查生成任务的退出状态、目标路径和更新时间，文件稳定后再读。",
        )
    } else if has(&[
        "assertionerror",
        "assertion failed",
        "panicked at",
        "test result: failed",
    ]) {
        (
            "assertion",
            "定位首个失败用例和期望差异，修复后复测受影响路径，保留原验收标准。",
        )
    } else if has(&["permission denied", "access is denied", "拒绝访问"]) {
        ("permission", "核对授权范围和路径，遇到真实权限拒绝应停止。")
    } else {
        (
            "execution",
            "检查最早的错误和退出码，用最小输入区分脚本、环境及依赖问题。",
        )
    };
    let mut hash = Sha256::new();
    hash.update(category.as_bytes());
    hash.update(row["exit_code"].as_i64().unwrap_or_default().to_le_bytes());
    // Distinct generic errors or failed assertions in the same suite are not retries.
    if matches!(category, "execution" | "assertion") {
        let line = message
            .lines()
            .find(|s| s.contains("error") || s.contains("failed") || s.contains("panicked at"))
            .or_else(|| message.lines().find(|s| !s.trim().is_empty()));
        hash.update(line.unwrap_or_default().trim().as_bytes());
    }
    Finding {
        category,
        next,
        signature: hash.finalize().into(),
        count: 1,
    }
}

struct Attempt {
    submitted: Instant,
    id: Option<Digest32>,
    scope: Digest32,
    // None is pending/unverified, Some(None) is a clean completion.
    outcome: Option<Option<Finding>>,
}

#[derive(Default)]
struct History(VecDeque<Attempt>);

impl History {
    fn observe(
        &mut self,
        scope: Option<Digest32>,
        row: &Value,
        first_page: bool,
    ) -> Option<Finding> {
        let now = Instant::now();
        while self
            .0
            .front()
            .is_some_and(|a| now.duration_since(a.submitted) > Duration::from_secs(1800))
        {
            self.0.pop_front();
        }
        let id = row["job_id"]
            .as_str()
            .map(|s| Digest32::from(Sha256::digest(s.as_bytes())));
        let index =
            if let Some(i) = id.and_then(|key| self.0.iter().position(|a| a.id == Some(key))) {
                i
            } else {
                // A status query without a known launch cannot create a new attempt.
                let scope = scope?;
                if self.0.len() >= 256 {
                    self.0.pop_front();
                }
                self.0.push_back(Attempt {
                    submitted: now,
                    id,
                    scope,
                    outcome: None,
                });
                self.0.len() - 1
            };
        if row["running"] == true
            || row["cancelled"] == true
            || row["recovered"] == true
            || row["executed"] == false
            || row["status"] == "unknown"
        {
            return None;
        }
        if let Some(result) = self.0[index].outcome {
            return result;
        }
        let failed = row["timed_out"] == true
            || row["exit_code"].as_i64().is_some_and(|n| n != 0)
            || row["reason"] == "failure_output";
        if !failed {
            if row["exit_code"] == 0
                && row["truncated"] != true
                && row["verified"] != false
                && first_page
                && row["has_more"]["stdout"] != true
                && row["has_more"]["stderr"] != true
                && row["stderr"].as_str().unwrap_or_default().is_empty()
                && matches!(
                    crate::recovery::classify("job", row)["status"].as_str(),
                    Some("passed" | "completed")
                )
            {
                self.0[index].outcome = Some(None);
            }
            return None;
        }
        let mut result = finding(row);
        let scope = self.0[index].scope;
        // Launch order is stable even when an older job is collected after a newer success.
        for older in self.0.range(..index).rev().filter(|a| a.scope == scope) {
            match older.outcome {
                None => continue,
                Some(Some(prev)) if prev.signature == result.signature => result.count += 1,
                _ => break,
            }
        }
        self.0[index].outcome = Some(Some(result));
        Some(result)
    }
}

static HISTORY: Mutex<History> = Mutex::new(History(VecDeque::new()));

fn annotate(args: &Value, request: &Value, row: &mut Value) {
    let scope = request["command"].as_str().map(|command| {
        let mut hash = Sha256::new();
        let shell = row["shell"]
            .as_str()
            .or_else(|| request["shell"].as_str())
            .unwrap_or("auto");
        serde_json::to_writer(
            &mut hash,
            &(
                &args["cwd"],
                &args["agent_id"],
                &args["task_id"],
                shell,
                command,
            ),
        )
        .expect("value digest");
        Digest32::from(hash.finalize())
    });
    let first_page = ["stdout", "stderr"]
        .iter()
        .all(|k| args["cursor"][*k].as_u64().unwrap_or_default() == 0);
    let result = HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .observe(scope, row, first_page);
    if let Some(finding) = result {
        let diagnosis = finding.describe();
        if let Some(info) = row.get_mut("guidance").and_then(Value::as_object_mut) {
            info.insert("repeated".into(), diagnosis["repeated"].clone());
            info.insert("next_action".into(), diagnosis["next_action"].clone());
            if finding.count > 1 {
                info.insert("stop_retry".into(), json!(true));
                info.insert("retryable".into(), json!(false));
            }
        }
        row["failure_diagnosis"] = diagnosis;
    }
}

pub(super) fn observe(name: &str, args: &Value, body: &mut Value) {
    match name {
        "run_batch" | "collect_jobs" => {
            let key = if name == "run_batch" {
                "results"
            } else {
                "jobs"
            };
            if let Some(rows) = body.get_mut(key).and_then(Value::as_array_mut) {
                for (i, row) in rows.iter_mut().enumerate() {
                    annotate(args, &args["commands"][i], row);
                }
            }
        }
        _ => annotate(args, args, body),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_order_caches_results_and_excludes_unknown_or_partial_success() {
        let mut h = History::default();
        let failure =
            |id: &str| json!({"job_id":id,"exit_code":1,"stderr":"MemoryError private-string"});
        let see = |h: &mut History, id: &str| h.observe(Some([1; 32]), &failure(id), true).unwrap();
        let one = see(&mut h, "a");
        assert_eq!(one.category, "memory_pressure");
        assert!(!one.describe().to_string().contains("private-string"));
        assert_eq!(h.observe(None, &failure("a"), true).unwrap().count, 1);
        assert!(h.observe(None, &failure("unknown"), true).is_none());
        assert_eq!(
            h.observe(Some([2; 32]), &failure("b"), true).unwrap().count,
            1
        );
        h.observe(
            Some([1; 32]),
            &json!({"exit_code":0,"truncated":true}),
            true,
        );
        h.observe(
            Some([1; 32]),
            &json!({"exit_code":0,"cancelled":true}),
            true,
        );
        assert_eq!(see(&mut h, "c").count, 2);
        h.observe(
            Some([1; 32]),
            &json!({"running":true,"job_id":"late"}),
            true,
        );
        h.observe(
            Some([1; 32]),
            &json!({"exit_code":0,"running":false,"stdout":"OK"}),
            true,
        );
        assert_eq!(h.observe(None, &failure("late"), true).unwrap().count, 3);
        assert_eq!(see(&mut h, "d").count, 1);
        let other = json!({"exit_code":1,"stderr":"RPC server is unavailable"});
        let crash = h.observe(Some([1; 32]), &other, true).unwrap();
        assert_eq!(crash.category, "process_crash");
        assert_eq!(crash.count, 1);
    }

    #[test]
    fn history_is_bounded_and_does_not_reanimate_evicted_jobs() {
        let mut h = History::default();
        for n in 0..300 {
            h.observe(
                Some([3; 32]),
                &json!({"job_id":n.to_string(),"running":true}),
                true,
            );
        }
        assert_eq!(h.0.len(), 256);
        assert!(h
            .observe(None, &json!({"job_id":"0","exit_code":1}), true)
            .is_none());
    }
}
