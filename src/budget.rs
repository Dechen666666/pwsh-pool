//! Admission for expensive exploration. Scope is the same connection and workspace as finish.
use super::{rows, Flow};
use serde_json::{json, Value};

#[derive(Default, Clone, Copy)]
pub(super) struct Budget {
    reads: u32,
    suites: u32,
}

fn full(cmd: &str) -> bool {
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

fn broad(a: &Value) -> u32 {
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
        if f["end"]
            .as_u64()
            .is_none_or(|end| end.saturating_sub(start) >= 160)
        {
            units += 1
        }
    }
    if !rows(&a["patterns"]).is_empty()
        && a["base"].as_str().unwrap_or_default().is_empty()
        && rows(&a["globs"]).is_empty()
        && rows(&a["paths"]).is_empty()
        && a["max_hits"].as_u64().unwrap_or(100) > 12
    {
        units += 1
    }
    units.min(3)
}

fn justified(a: &Value) -> bool {
    let reason = a["focus_reason"].as_str().unwrap_or_default();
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
                };
            }
            Budget {
                reads: 2 + gaps,
                suites: if gaps >= 3 { 2 } else { 1 },
            }
        } else {
            Budget {
                reads: 8 + gaps,
                suites: 2,
            }
        }
    }

    pub(super) fn admit(&mut self, name: &str, a: &Value) -> Option<Value> {
        let limit = self.limits();
        let read = matches!(name, "read_files" | "inspect_files" | "search_files");
        let mut cost = Budget::default();
        if read {
            if !justified(a) {
                cost.reads = broad(a)
            }
        } else {
            let requests = if name == "run_batch" {
                rows(&a["commands"])
            } else {
                std::slice::from_ref(a)
            };
            for req in requests {
                if req["command"].as_str().is_some_and(full) && !justified(req) {
                    cost.suites += 1
                }
            }
        }
        let spent = self.budget;
        if (cost.reads > 0 && spent.reads + cost.reads > limit.reads)
            || (cost.suites > 0 && spent.suites + cost.suites > limit.suites)
        {
            let hint = if read {
                "未执行。改用 context_pack(query=符号) 查图谱、精确行或 max_hits≤12。确需广读时填 focus_reason='验收缺口 | 所需操作 | 完成条件'。"
            } else {
                "未执行。优先局部测试，必测和终验请在对应命令填 focus_reason='验收缺口 | 所需操作 | 完成条件' 真跑。批量请求整批未启动。"
            };
            return Some(json!({"ok":false,"executed":false,"checkpoint":hint,
                "budget":{"read_used":spent.reads,"read_limit":limit.reads,"suite_used":spent.suites,"suite_limit":limit.suites,
                "phase":if self.remaining==Some(0){"reported_ready"}else if self.closing{"finish"}else{"explore"},
                "gaps":self.remaining},"status":"checkpoint_required"}));
        }
        self.budget.reads += cost.reads;
        self.budget.suites += cost.suites;
        None
    }

    pub(super) fn budget_hint(&self) -> Option<Value> {
        let limit = self.limits();
        if self.budget.reads == 0 && self.budget.suites == 0 {
            return None;
        }
        let remaining = limit.reads.saturating_sub(self.budget.reads);
        let suites = limit.suites.saturating_sub(self.budget.suites);
        if remaining > 1 && suites > 0 {
            return None;
        }
        Some(
            json!({"wide_read_units_left":remaining,"full_suites_left":suites,
            "next":"优先 context_pack 查图谱并核实原文，必要广读和全测用 focus_reason='缺口 | 动作 | 完成条件'。"}),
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
        a["focus_reason"] = json!("接口缺口 | 阅读实现 | 核实调用条件");
        assert!(flow.admit("read_files", &a).is_none());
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
        assert!(flow
            .admit(
                "start_long",
                &json!({"command":"cargo test","focus_reason":"最终验收 | 全量回归 | 全部通过"})
            )
            .is_none());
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
