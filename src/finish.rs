//! Connection-local closeout feedback and broad-work checkpoints.
#[path = "budget.rs"]
mod budget;
pub(crate) use budget::full;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub(crate) fn broad(a: &Value) -> bool {
    budget::broad(a) > 0
}

type Key = [u8; 32];
fn key(s: &str) -> Key {
    Sha256::digest(s.as_bytes()).into()
}

#[derive(Default)]
struct Flow {
    last: Option<Instant>,
    task: Option<Key>,
    snapshot: Option<Key>,
    remaining: Option<usize>,
    closing: bool,
    idle: u32,
    budget: budget::Budget,
    failures: HashMap<Key, u32>,
    pending: HashMap<Key, Option<Key>>,
}
static FLOWS: LazyLock<Mutex<HashMap<Key, Flow>>> = LazyLock::new(Default::default);
fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

impl Flow {
    fn checklist(&mut self, a: &Value, b: &Value) -> u64 {
        let id = a["task_id"].as_str().map(key);
        if self.task.is_some() && self.task != id {
            let pending = std::mem::take(&mut self.pending);
            *self = Self {
                pending,
                ..Default::default()
            };
        }
        self.task = id;
        let gaps = rows(&b["gaps"]);
        let mark = key(&json!([b["counts"], gaps, b["stale_ids"]]).to_string());
        if self.snapshot.replace(mark) != Some(mark) {
            self.budget = budget::Budget::default();
            self.idle = 0;
        }
        self.remaining = Some(gaps.len());
        self.closing |= matches!(
            a["stage"].as_str(),
            Some("finish" | "closeout" | "收尾" | "验收")
        ) || b["counts"]["unverified"] == 0
            || b["counts"]["failed"].as_u64().unwrap_or(0) > 0;
        gaps.iter()
            .filter(|r| r["status"] == "failed")
            .filter_map(|r| r["failed_rounds"].as_u64())
            .max()
            .unwrap_or(0)
    }

    fn check(&mut self, test: Option<Key>, r: &Value) -> u64 {
        let Some(test) = test else { return 0 };
        self.closing = true;
        if r["executed"] == false
            || r["cancelled"] == true
            || r["timed_out"] == true
            || r["job_timed_out"] == true
        {
            return 0;
        }
        let Some(code) = r["exit_code"].as_i64() else {
            return 0;
        };
        if code == 0 {
            if crate::guard::successful(r) {
                if self.failures.remove(&test).is_some() {
                    self.idle = 0
                }
            }
            return 0;
        }
        if self.failures.len() >= 64 && !self.failures.contains_key(&test) {
            self.failures.clear()
        }
        let n = self.failures.entry(test).or_default();
        *n = n.saturating_add(1);
        if *n == 1 {
            self.idle = 0
        }
        (*n).into()
    }

    fn launch(&mut self, a: &Value, r: &Value, id: &Value, scoped: bool) -> u64 {
        let cmd = a["command"].as_str().unwrap_or_default().trim();
        let lc = cmd.to_ascii_lowercase();
        let test = scoped
            || crate::guard::is_check(cmd)
            || lc.contains("run_tests_fast.ps1")
            || lc.contains("voyage_run.ps1")
            || lc.contains("--headless")
            || lc.contains("playtest")
            || lc.contains("smoke_test");
        self.closing |= test
            || [
                "--export-release",
                "--export-debug",
                "npm run package",
                "cargo package",
                "build --release",
            ]
            .iter()
            .any(|s| lc.contains(s));
        let tag = test.then(|| key(cmd));
        if r["running"] == true || r["queued"] == true {
            if let Some(job) = id.as_str().filter(|_| self.pending.len() < 128) {
                self.pending.insert(key(job), tag);
            }
            return 0;
        }
        self.check(tag, r)
    }

    fn observe(&mut self, name: &str, a: &Value, b: &Value) -> Option<Value> {
        self.last = Some(Instant::now());
        self.idle = self.idle.saturating_add(1);
        let report =
            name == "task_state" && b["ok"] == true && b["total"].as_u64().unwrap_or(0) > 0;
        let mut rounds = 0;
        if report {
            rounds = self.checklist(a, b)
        }
        if (name == "batch_edit" && b["verified"] == true && a["preview"] != true)
            || (name == "edit_and_check" && b["receipt"].is_string())
        {
            self.idle = 0;
            self.remaining = None;
            self.snapshot = None;
            self.budget = budget::Budget::default();
        }
        match name {
            "start_long" | "run_short" => rounds = self.launch(a, b, &b["job_id"], false),
            "edit_and_check" => rounds = self.launch(a, &b["check"], &b["job_id"], true),
            "run_batch" => {
                for (arg, r) in rows(&a["commands"]).iter().zip(rows(&b["results"])) {
                    rounds = rounds.max(self.launch(arg, r, &r["job_id"], false));
                }
            }
            "collect_jobs" | "job" | "wait_for" | "cancel_job" => {
                if a["action"] == "log" {
                    return None;
                }
                let replies = if name == "collect_jobs" {
                    rows(&b["jobs"])
                } else {
                    std::slice::from_ref(b)
                };
                let mut changed = false;
                for r in replies {
                    if r["running"] != false
                        && !r["exit_code"].is_number()
                        && r["cancelled"] != true
                    {
                        continue;
                    }
                    if let Some(id) = r["job_id"].as_str().or_else(|| a["job_id"].as_str()) {
                        if let Some(tag) = self.pending.remove(&key(id)) {
                            changed = true;
                            rounds = rounds.max(self.check(tag, r));
                        }
                    }
                }
                if !changed {
                    return None;
                }
                self.idle = 0;
            }
            _ => {}
        }
        let ready = report && b["ready"] == true && self.pending.is_empty() && rounds == 0;
        if ready && !self.failures.is_empty() {
            return Some(
                json!({"action":"review_failures","hint":"清单已报通过，但本连接仍有失败记录。核对是否已被其他证据覆盖或与交付无关，确认后直接交付，勿盲目重跑。"}),
            );
        }
        if ready {
            self.closing = false;
            self.idle = 0;
            return Some(
                json!({"action":"deliver","hint":"清单已报验通过。确认覆盖用户要求、环境未变且必测已真跑后立即交付，列证据和限制，不再扩项。"}),
            );
        }
        let stalled = self.idle >= 4 && self.idle % 4 == 0;
        if !self.closing && !report && self.pending.is_empty() && !(stalled && self.task.is_some())
        {
            return None;
        }
        let (action, hint) = if rounds >= 3 {
            ("reassess","暂停同一路径，重审根因和交付影响，区分产品、测试驱动与环境。只修阻塞项，必验失败不能跳过。")
        } else if rounds == 2 {
            (
                "change_diagnostic",
                "两次失败，换诊断方法。比较失败证据，最小复现，先区分产品问题和测试脚本问题。",
            )
        } else if !self.pending.is_empty() {
            (
                "collect",
                "仅做不改测试输入的必要独立项，否则等原任务。先看失败，勿重交或短轮询。",
            )
        } else if stalled {
            ("review_progress","连续调用未观察到新验收证据。复用已读结果，下一步须解决具体缺口，齐备即交付，保留必要复核。")
        } else if report && b["counts"]["blocked"].as_u64().unwrap_or(0) > 0 {
            (
                "resolve_blocker",
                "先处理能解除阻塞的项。需外部条件时说明缺口，不得记为通过。",
            )
        } else if b["executed"] == false
            || name == "search_files"
            || name == "read_files"
            || name == "inspect_files"
            || name == "context_pack"
            || name == "graph_lookup"
            || name == "edit_snapshot"
        {
            if b["executed"] != false && self.idle > 1 {
                return None;
            }
            (
                "scope",
                "这一步对应哪项验收缺口？无关阅读、重构和额外测试先停，独立复核及必要复测保留。",
            )
        } else if !self.closing {
            return None;
        } else {
            ("verify_gaps","还缺哪项？这步能补上吗？补完能交付吗？只修阻塞项，区分产品与测试故障。复用有效证据，最终验收真跑，达标即交付。")
        };
        let mut out = json!({"action":action,"hint":hint});
        if rounds > 0 {
            out["failed_rounds"] = json!(rounds)
        }
        if let Some(n) = self.remaining.filter(|n| *n > 0) {
            out["last_gap_count"] = json!(n)
        }
        if report {
            out["next_ids"] = json!(rows(&b["gaps"])
                .iter()
                .filter_map(|g| g["id"].as_str())
                .take(3)
                .collect::<Vec<_>>())
        }
        Some(out)
    }
}

fn root_key(a: &Value) -> Option<Key> {
    Some(key(&a["cwd"]
        .as_str()?
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()))
}

pub(crate) fn before(name: &str, a: &Value) -> Option<Value> {
    if !matches!(
        name,
        "read_files"
            | "search_files"
            | "inspect_files"
            | "parallel_batch"
            | "execute_pipeline"
            | "run_short"
            | "start_long"
            | "run_batch"
    ) {
        return None;
    }
    let root = root_key(a)?;
    let mut flows = FLOWS.lock().ok()?;
    if let Some(f) = flows.get_mut(&root) {
        if f.last
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(1800))
        {
            *f = Flow::default()
        }
        f.last = Some(Instant::now());
        return f.admit(name, a);
    }
    if flows.len() >= 32 {
        if let Some(old) = flows.iter().min_by_key(|(_, f)| f.last).map(|(k, _)| *k) {
            flows.remove(&old);
        }
    }
    let mut fresh = Flow {
        last: Some(Instant::now()),
        ..Default::default()
    };
    let decision = fresh.admit(name, a);
    flows.insert(root, fresh);
    decision
}

pub(crate) fn advise(name: &str, a: &Value, b: &mut Value) {
    if !b.is_object() || matches!(name, "session_stats" | "plan_tasks") {
        return;
    }
    let Ok(mut flows) = FLOWS.lock() else { return };
    flows.retain(|_, f| {
        f.last
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1800))
    });
    if matches!(name, "job" | "collect_jobs" | "wait_for" | "cancel_job") {
        for f in flows.values_mut() {
            if f.pending.is_empty() {
                continue;
            }
            let before = f.idle;
            let last = f.last;
            let count = f.pending.len();
            if let Some(h) = f.observe(name, a, b) {
                b["finish"] = h
            }
            if f.pending.len() == count {
                f.idle = before;
                f.last = last
            }
        }
        return;
    }
    let Some(root) = root_key(a) else { return };
    if flows.len() >= 32 && !flows.contains_key(&root) {
        if let Some(old) = flows.iter().min_by_key(|(_, f)| f.last).map(|(k, _)| *k) {
            flows.remove(&old);
        }
    }
    let flow = flows.entry(root).or_default();
    if b["status"] == "checkpoint_required" {
        return;
    }
    flow.account(name, a, b);
    if let Some(h) = flow.observe(name, a, b) {
        b["finish"] = h
    }
    if matches!(
        name,
        "read_files"
            | "inspect_files"
            | "search_files"
            | "context_pack"
            | "parallel_batch"
            | "execute_pipeline"
            | "run_short"
            | "start_long"
            | "run_batch"
    ) {
        if let Some(h) = flow.budget_hint() {
            b["budget_hint"] = h
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_once() {
        let mut f = Flow::default();
        let a = json!({"command":"cargo test"});
        let b = json!({"job_id":"j","running":true});
        let end = json!({"job_id":"j","running":false,"exit_code":1});
        assert_eq!(
            f.observe("start_long", &a, &b).unwrap()["action"],
            "collect"
        );
        f.observe("collect_jobs", &json!({}), &json!({"jobs":[end]}));
        assert!(f.observe("job", &b, &end).is_none());
        assert_eq!(
            f.observe("run_short", &a, &end).unwrap()["action"],
            "change_diagnostic"
        );
        assert_eq!(
            f.observe("run_short", &a, &end).unwrap()["action"],
            "reassess"
        );
        let done = f.observe("run_short", &a, &json!({"exit_code":0})).unwrap();
        assert_ne!(done["action"], "deliver");
        assert!(f.failures.is_empty());
    }
    #[test]
    fn no_early_delivery() {
        let mut f = Flow::default();
        let r = json!({"ok":true,"total":1,"ready":true,"gaps":[],"counts":{"unverified":0}});
        let a = json!({"task_id":"demo","stage":"finish"});
        f.observe(
            "run_batch",
            &json!({"commands":[{"command":"npm test"}]}),
            &json!({"results":[{"running":true,"job_id":"t"}]}),
        );
        assert_eq!(
            f.observe("task_state", &a, &r).unwrap()["action"],
            "collect"
        );
        f.observe(
            "wait_for",
            &json!({}),
            &json!({"job_id":"t","running":false,"exit_code":0}),
        );
        assert_eq!(
            f.observe("task_state", &a, &r).unwrap()["action"],
            "deliver"
        );
    }
}
