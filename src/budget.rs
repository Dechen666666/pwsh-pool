//! Admission for expensive exploration. Scope is the same connection and workspace as finish.
use super::{rows, Flow, Key};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Budget {
    reads: u32,
    suites: u32,
    returned: Volume,
    recent: VecDeque<Key>,
    review_used: bool,
}

#[derive(Default, Copy, Clone)]
struct Volume {
    chars: u32,
    lines: u32,
    repeats: u32,
}

impl Budget {
    fn used(&self) -> u32 {
        // Admission already charged the request. Charge only the excess volume,
        // then one extra unit per unchanged excerpt in the recent window.
        self.reads
            .max(self.returned.chars / 6000)
            .max(self.returned.lines / 160)
            .saturating_add(self.returned.repeats)
    }

    fn measure(&mut self, b: &Value) {
        for field in ["files", "snippets", "matches", "candidates"] {
            for item in rows(&b[field]) {
                let Some(text) = item["text"].as_str() else {
                    continue;
                };
                let start = item["start"]
                    .as_u64()
                    .or_else(|| item["line"].as_u64())
                    .unwrap_or(1);
                let path = item["path"]
                    .as_str()
                    .unwrap_or_default()
                    .replace('\\', "/")
                    .to_lowercase();
                let mut hash = Sha256::new();
                hash.update(path.as_bytes());
                hash.update(start.to_le_bytes());
                let mut count = 0;
                for part in rows(&item["before"])
                    .iter()
                    .filter_map(Value::as_str)
                    .chain(std::iter::once(text))
                    .chain(rows(&item["after"]).iter().filter_map(Value::as_str))
                {
                    hash.update(part.len().to_le_bytes());
                    hash.update(part.as_bytes());
                    count += part.chars().count() as u32;
                    if !part.is_empty() || field == "matches" {
                        self.returned.lines = self
                            .returned
                            .lines
                            .saturating_add(part.lines().count().max(1) as u32);
                    }
                }
                if count == 0 {
                    continue;
                }
                self.returned.chars = self.returned.chars.saturating_add(count);
                let id: Key = hash.finalize().into();
                if self.recent.contains(&id) {
                    self.returned.repeats = self.returned.repeats.saturating_add(1);
                }
                if self.recent.len() == 128 {
                    self.recent.pop_front();
                }
                self.recent.push_back(id);
            }
        }
    }
}

pub(crate) fn full(cmd: &str) -> bool {
    let cmd = cmd
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    matches!(
        cmd.as_str(),
        "cargo test"
            | "cargo test --workspace"
            | "cargo test --all"
            | "cargo test --release"
            | "npm test"
            | "npm run test"
            | "npm run check"
            | "pnpm test"
            | "pnpm run check"
            | "yarn test"
            | "bun test"
            | "python -m unittest"
            | "python -m unittest discover"
            | "pytest"
            | "pytest -q"
            | "python -m pytest"
            | "python -m pytest -q"
            | "go test ./..."
            | "dotnet test"
            | "vitest run"
            | "npx vitest run"
            | "npx playwright test"
            | "node --test"
    ) || crate::guard::whole_runner(&cmd)
}

pub(crate) fn broad(a: &Value) -> u32 {
    let mut lines = 0u64;
    let mut units = 0;
    for f in rows(&a["files"]) {
        let path = f["path"]
            .as_str()
            .unwrap_or_default()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        if matches!(
            path.to_ascii_lowercase().as_str(),
            "agents.md" | "agents.override.md" | "skill.md" | "claude.md"
        ) {
            continue;
        }
        let start = f["start"].as_u64().unwrap_or(1);
        if let Some(end) = f["end"].as_u64() {
            lines = lines.saturating_add(end.saturating_sub(start).saturating_add(1));
        } else {
            units += 1;
        }
    }
    // Splitting one large read into many small ranges still costs a unit.
    units += (lines.saturating_sub(1) / 160).min(3) as u32;
    if !rows(&a["patterns"]).is_empty()
        && matches!(
            a["base"].as_str().unwrap_or_default(),
            "" | "." | "./" | ".\\"
        )
        && rows(&a["globs"])
            .iter()
            .all(|g| matches!(g.as_str(), Some("*" | "**" | "**/*")))
        && a["max_hits"].as_u64().unwrap_or(80) > 12
    {
        units += 1
    }
    units.min(3)
}

fn justified(a: &Value) -> bool {
    valid_reason(a["focus_reason"].as_str().unwrap_or_default())
}

fn valid_reason(reason: &str) -> bool {
    let mut fields = reason.split('|').map(str::trim);
    let mut seen = Vec::new();
    for _ in 0..3 {
        let Some(s) = fields.next() else { return false };
        if s.chars().filter(|c| c.is_alphanumeric()).count() < 2 || seen.contains(&s) {
            return false;
        }
        seen.push(s)
    }
    fields.next().is_none()
}

fn review(a: &Value) -> bool {
    let Some(reason) = a["focus_reason"].as_str() else {
        return false;
    };
    let reason = reason.trim();
    reason
        .strip_prefix("必要复核:")
        .or_else(|| reason.strip_prefix("final:"))
        .is_some_and(valid_reason)
}

// Composed reads are admitted as a unit. Every broad child must justify
// the exception, never accept one reason for unrelated sibling reads.
fn request(name: &str, a: &Value) -> (u32, bool) {
    let field = match name {
        "parallel_batch" => "items",
        "execute_pipeline" => "steps",
        _ => return (broad(a), review(a)),
    };
    let mut cost = 0;
    let mut override_ok = true;
    for child in rows(&a[field]) {
        let args = &child["args"];
        let units = broad(args);
        if units > 0 {
            cost += units;
            override_ok &= review(args);
        }
    }
    (cost, override_ok)
}

impl Flow {
    fn limits(&self) -> Budget {
        if self.remaining == Some(0) {
            return Budget::default();
        }
        let gaps = self.remaining.unwrap_or(1).min(4) as u32;
        if self.closing {
            if self.idle >= 4 || !self.pending.is_empty() || self.failures.values().any(|v| *v >= 2)
            {
                return Budget {
                    reads: 2,
                    suites: 1,
                    ..Default::default()
                };
            }
            Budget {
                reads: 2 + gaps,
                suites: if gaps >= 3 { 2 } else { 1 },
                ..Default::default()
            }
        } else {
            Budget {
                reads: 6 + gaps,
                suites: 2,
                ..Default::default()
            }
        }
    }

    pub(super) fn admit(&mut self, name: &str, a: &Value) -> Option<Value> {
        let limit = self.limits();
        let read = matches!(
            name,
            "read_files" | "inspect_files" | "search_files" | "parallel_batch" | "execute_pipeline"
        );
        let spent = &mut self.budget;
        let used = spent.used();
        if read {
            let (cost, review) = request(name, a);
            if cost == 0 {
                return None;
            }
            if used.saturating_add(cost) <= limit.reads || (review && !spent.review_used) {
                spent.review_used |= used.saturating_add(cost) > limit.reads;
                spent.reads = spent.reads.saturating_add(cost);
                return None;
            }
        } else {
            let requests = if name == "run_batch" {
                rows(&a["commands"])
            } else {
                std::slice::from_ref(a)
            };
            let (mut required, mut total) = (0, 0);
            for req in requests {
                if req["command"].as_str().is_some_and(full) {
                    total += 1;
                    required += u32::from(!justified(req));
                }
            }
            // Mandatory runs count towards usage but are never denied by the quota.
            if required == 0 || spent.suites.saturating_add(required) <= limit.suites {
                spent.suites = spent.suites.saturating_add(total);
                return None;
            }
        }
        let hint = if !read {
            "未执行。优先局部测试，必测和终验在对应命令填 focus_reason='验收缺口 | 所需操作 | 完成条件' 真跑。批量请求整批未启动。"
        } else if spent.review_used {
            "未执行。单次广读复核已使用。请复用证据或选 context_pack、合计≤160行的片段、max_hits≤12。focus_reason 不会重置额度。"
        } else {
            "未执行。先选 context_pack、合计≤160行的片段或 max_hits≤12。必要广读仅一次，填 focus_reason='必要复核:缺口 | 动作 | 完成条件' 或 'final:gap | action | criterion'。"
        };
        Some(json!({"ok":false,"executed":false,"checkpoint":hint,
            "budget":{"read_used":used,"read_limit":limit.reads,"suite_used":spent.suites,"suite_limit":limit.suites,
            "chars":spent.returned.chars,"lines":spent.returned.lines,"repeats":spent.returned.repeats,
            "review_used":spent.review_used,
            "phase":if self.remaining==Some(0){"reported_ready"}else if self.closing{"finish"}else{"explore"},
            "gaps":self.remaining},"status":"checkpoint_required"}))
    }

    pub(super) fn account(&mut self, name: &str, a: &Value, b: &mut Value) {
        let spent = &mut self.budget;
        let before = spent.returned;
        match name {
            "parallel_batch" => {
                for row in rows(&b["results"]) {
                    spent.measure(&row["result"]);
                }
            }
            "execute_pipeline" => {
                if let Some(steps) = b["steps"].as_object() {
                    for step in steps.values() {
                        spent.measure(&step["result"]);
                    }
                }
            }
            "read_files" | "inspect_files" | "search_files" | "context_pack" | "graph_lookup" => {
                spent.measure(b)
            }
            _ => return,
        }
        let after = spent.returned;
        let review = spent.review_used && b["original_read_executed"] != false && {
            let (cost, review) = request(name, a);
            cost > 0 && review
        };
        if before.lines != after.lines || review {
            b["read_meter"] = json!({"chars":after.chars-before.chars,"lines":after.lines-before.lines,
                "repeats":after.repeats-before.repeats,"review_override":review});
        }
    }

    pub(super) fn budget_hint(&self) -> Option<Value> {
        let limit = self.limits();
        let spent = &self.budget;
        let used = spent.used();
        if used == 0 && spent.suites == 0 {
            return None;
        }
        let remaining = limit.reads.saturating_sub(used);
        let suites = limit.suites.saturating_sub(spent.suites);
        if remaining > 1 && suites > 0 {
            return None;
        }
        Some(
            json!({"wide_read_units_left":remaining,"full_suites_left":suites,
            "chars":spent.returned.chars,"lines":spent.returned.lines,"repeats":spent.returned.repeats,
            "review_used":spent.review_used,
            "next":if spent.review_used {
                "请复用证据、查图谱或读精确片段。必测全套用三段 focus_reason。"
            } else {
                "优先查图谱和精确片段。超额广读仅一次，填 focus_reason='必要复核:缺口 | 动作 | 完成条件'。必测全套可用普通三段理由。"
            }}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn targeted_and_justified_work_always_pass() {
        let mut flow = Flow {
            remaining: Some(0),
            closing: true,
            ..Default::default()
        };
        let mut a = json!({"files":[{"path":"src/lib.rs"}]});
        assert_eq!(flow.admit("read_files", &a).unwrap()["executed"], false);
        for bad in ["repeat", "abc | abc | abc", " | | ", "a | b | c"] {
            a["focus_reason"] = json!(bad);
            assert!(flow.admit("read_files", &a).is_some());
        }
        for bad in [
            "接口缺口 | 阅读实现 | 核实调用条件",
            "final: | read all | done",
            "必要复核: | 阅读实现 | 核实调用条件",
        ] {
            a["focus_reason"] = json!(bad);
            assert!(flow.admit("read_files", &a).is_some());
        }
        a["focus_reason"] = json!("必要复核:接口缺口 | 阅读实现 | 核实调用条件");
        assert!(flow.admit("read_files", &a).is_none());
        assert!(flow.admit("read_files", &a).is_some());
        for small in [
            json!({"files":[{"path":"CLAUDE.md"}]}),
            json!({"files":[{"path":"a","start":10,"end":169}]}),
            json!({"patterns":["demo"],"max_hits":12}),
        ] {
            assert!(flow.admit("inspect_files", &small).is_none())
        }
        for cmd in [
            "cargo test --test protocol",
            "pytest tests/cli.py",
            "tools/run_tests_fast.ps1 -Tests api",
            "tools/run_tests_fast.ps1 -Final",
            "git status",
        ] {
            assert!(flow.admit("run_short", &json!({"command":cmd})).is_none());
        }
        let mandatory =
            json!({"command":"cargo test","focus_reason":"最终验收 | 全量回归 | 全部通过"});
        for _ in 0..3 {
            assert!(flow.admit("start_long", &mandatory).is_none());
        }
        assert_eq!(flow.budget.suites, 3);
    }
    #[test]
    fn justified_reads_are_bounded_even_when_batched() {
        let mut flow = Flow::default();
        let mut a = json!({"files":[{"path":"src/lib.rs"}],
            "focus_reason":"检查入参 | 阅读实现 | 确认边界"});
        for _ in 0..flow.limits().reads {
            assert!(flow.admit("read_files", &a).is_none());
        }
        for _ in 0..11 {
            assert!(flow.admit("read_files", &a).is_some());
        }
        let mut batch = json!({"items":[{"tool":"read_files","args":a}]});
        assert!(flow.admit("parallel_batch", &batch).is_some());
        a["focus_reason"] = json!("final:API gap | verify exports | contract checked");
        batch["items"][0]["args"] = a.clone();
        assert!(flow.admit("parallel_batch", &batch).is_none());
        assert!(flow.admit("read_files", &a).is_some());
        let mut b = json!({"results":[{"result":{"files":[{"path":"src/lib.rs","text":"例子"}]}}]});
        flow.account("parallel_batch", &batch, &mut b);
        assert_eq!(b["read_meter"]["review_override"], true);
        assert_eq!(b["read_meter"]["chars"], 2);
        assert!(flow
            .admit(
                "inspect_files",
                &json!({"files":[{"path":"a","end":90},{"path":"b","end":90}]})
            )
            .is_some());
        assert!(flow
            .admit(
                "inspect_files",
                &json!({"files":[{"path":"a","end":80},{"path":"b","end":80}]})
            )
            .is_none());
    }

    #[test]
    fn actual_volume_is_scoped_and_counts_changed_text_once() {
        let mut flow = Flow::default();
        let a = json!({"query":"example"});
        let mut b = json!({"snippets":[{"path":"src/A.rs","line":7,"text":"行\n".repeat(320)}]});
        flow.account("context_pack", &a, &mut b);
        assert_eq!(b["read_meter"]["chars"], 640);
        assert_eq!(b["read_meter"]["lines"], 320);
        assert_eq!(flow.budget.used(), 2);
        let mut guide = json!({"mode":"graph_guide","original_read_executed":false,
            "candidates":[{"path":"src\\a.rs","start":7,"text":"行\n".repeat(320)}]});
        flow.account("inspect_files", &a, &mut guide);
        assert_eq!(guide["read_meter"]["repeats"], 1);
        assert_eq!(flow.budget.used(), 5);
        guide["candidates"][0]["text"] = json!("文".repeat(6000));
        flow.account("inspect_files", &a, &mut guide);
        assert_eq!(guide["read_meter"]["repeats"], 0);
        let mut hits = json!({"steps":{"q":{"result":{"matches":[
            {"text":"secret-demo","line":7,"before":["a"],"after":["b"]}]}}}});
        flow.account("execute_pipeline", &a, &mut hits);
        assert_eq!(hits["read_meter"]["lines"], 3);
        assert_eq!(hits["read_meter"]["chars"], 13);
        assert!(!hits["read_meter"].to_string().contains("secret-demo"));
        let mut fresh = Flow::default();
        fresh.account("inspect_files", &a, &mut guide);
        assert_eq!(fresh.budget.used(), 1);
        assert_eq!(guide["read_meter"]["repeats"], 0);
    }

    #[test]
    fn atomic_batch_and_progress() {
        let mut flow = Flow {
            closing: true,
            remaining: Some(1),
            ..Default::default()
        };
        let pair = json!({"commands":[{"command":"cargo test"},{"command":"npm run check"}]});
        assert!(flow.admit("run_batch", &pair).is_some());
        assert_eq!(flow.budget.suites, 0);
        let one = json!({"command":"npm test"});
        assert!(flow.admit("start_long", &one).is_none());
        assert!(flow.admit("start_long", &one).is_some());
        flow.observe("batch_edit", &json!({}), &json!({"verified":true}));
        assert!(flow.admit("start_long", &one).is_none());
        flow.remaining = Some(4);
        assert_eq!(flow.limits().reads, 6);
        flow.idle = 4;
        assert_eq!(flow.limits().reads, 2);
    }
}
