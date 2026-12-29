//! Optional prompt hints and delegation scope checks for the stdio assist hook.
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

const SECURITY: &str = "ecc-security-review";
const TDD: &str = "mattpocock-skills:tdd";
const DEBUG: &str = "mattpocock-skills:diagnosing-bugs";
const REACT: &str = "ecc-react-performance";
const MCP: &str = "ecc-mcp-server-patterns";
const DATABASE: &str = "ecc-database-migrations";
const API: &str = "ecc-api-design";
const E2E: &str = "ecc-e2e-testing";
const DOMAIN: &str = "mattpocock-skills:domain-modeling";
const DESIGN: &str = "mattpocock-skills:codebase-design";
const REVIEW: &str = "mattpocock-skills:code-review";
const SEARCH: &str = "ecc-search-first";
const TEST: &str = "ecc-tdd-workflow";
const VERIFY: &str = "ecc-verification-loop";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("invalid built-in assist pattern")
}

static ROUTES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        (SECURITY, r"(?:安全|权限)(?:审查|审计|评审|检查)|security (?:review|audit)|access control review"),
        (TDD, r"测试驱动|(?:^|[^a-z0-9_])tdd(?:$|[^a-z0-9_])|先写(?:失败|红灯)测试"),
        (DEBUG, r"复杂故障|性能(?:回退|退化|劣化)|(?:查找|排查|分析|诊断|定位|调查|复现).{0,24}(?:根因|卡死|卡顿|崩溃|死锁|闪退|超时|内存泄漏|性能瓶颈|故障|偶发|异常)|(?:根因|故障)排查|debug this|\bdiagnose\b|performance regression|debug (?:a |the )?(?:bug|crash|deadlock)|root cause analysis|定位性能问题"),
        (REACT, r"react\s*(?:性能|渲染优化|渲染性能)|(?:优化|改进)\s*react\s*渲染|react performance"),
        (MCP, r"(?:开发|设计|实现|构建|新增)\s*(?:一个|新的)?\s*mcp\s*(?:服务|server)|(?:build|implement|design) (?:an? )?mcp server"),
        (DATABASE, r"数据库迁移|迁移数据库|表结构迁移|database migration"),
        (API, r"api\s*(?:设计|接口设计)|接口规范设计|设计\s*(?:restful\s*)?api|\bapi design\b|design (?:an? )?(?:rest )?api\b"),
        (E2E, r"端到端测试|e2e\s*(?:测试|test)|playwright\s*(?:用例|测试)|end[- ]to[- ]end tests?\b"),
        (DOMAIN, r"领域建模|领域模型|domain modell?ing"),
        (DESIGN, r"模块边界|模块接口设计|模块设计|codebase design"),
        (REVIEW, r"审查差异|对比提交|审查.{0,12}(?:pr|提交|变更|代码|改动)|代码审查|review (?:diff|changes since|this pr)|code review|review (?:the |a )?(?:patch|pull request)"),
        (SEARCH, r"技术选型|(?:新增|引入|选用).{0,6}依赖|(?:库|框架|依赖)选型|library selection|choose (?:a |an )?(?:library|framework)"),
        (TEST, r"补(?:充|上|写|少量|几个|一组)?(?:回归测试|回归用例|单测|单元测试)|回归用例|(?:add|write) (?:a )?(?:unit|regression) tests?"),
        (VERIFY, r"集成验收|合并前检查|交付前检查|发布前验证|release verification|integration verification|发布前检查|最终验收"),
    ]
    .into_iter()
    .map(|(name, source)| (name, pattern(source)))
    .collect()
});

fn phase(stage: &str) -> &'static [&'static str] {
    let stage = stage.trim().to_ascii_lowercase();
    let stage = stage.strip_suffix("阶段").unwrap_or(&stage).trim();
    match stage {
        "plan" | "planning" | "research" | "discovery" | "规划" | "计划" | "调研" | "选型" => {
            &[SEARCH, DOMAIN, DESIGN, API]
        }
        "design" | "architecture" | "设计" | "架构" => {
            &[API, DOMAIN, DESIGN, MCP, DATABASE, SEARCH]
        }
        "diagnose" | "diagnosis" | "debug" | "debugging" | "investigate" | "investigation"
        | "诊断" | "调试" | "排查" | "定位" => &[DEBUG, REACT],
        "implement" | "implementation" | "coding" | "develop" | "开发" | "编码" | "实现" => {
            &[TDD, MCP, DATABASE, REACT, API, TEST, E2E]
        }
        "test" | "testing" | "tests" | "测试" | "单测" => &[TDD, E2E, TEST],
        "review" | "audit" | "审查" | "评审" | "审核" => &[SECURITY, REVIEW],
        "security" | "安全" | "安全审查" => &[SECURITY],
        "verify" | "verification" | "acceptance" | "release" | "delivery" | "integration"
        | "验收" | "验证" | "集成" | "交付" | "发布" => &[VERIFY, E2E, SECURITY],
        _ => &[],
    }
}

fn unquoted(prompt: &str) -> String {
    static INLINE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"“[^”]*”|「[^」]*」|"[^"\n]*"|\x60[^\x60\n]*\x60"#));
    let mut text = String::new();
    let mut fence = None;
    for line in prompt.lines().map(str::trim_start) {
        if let Some(marker) = fence {
            if line.starts_with(marker) {
                fence = None;
            }
        } else if line.starts_with("~~~") || line.starts_with("\x60\x60\x60") {
            fence = Some(&line[..3]);
        } else if !line.starts_with('>') {
            text.push_str(line);
            text.push('\n');
        }
    }
    INLINE.replace_all(&text, " ").into_owned()
}

/// A known stage changes eligibility and priority only. It cannot create intent.
pub fn recommend(text: &str, stage: &str) -> Option<String> {
    static MANUAL: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"^\s*/|[/$](?:mattpocock-skills:|ecc-|matt-)|^\s*(?:请|帮我)?(?:只需|仅需|只|仅)(?:做)?(?:翻译|解释|总结|改名|改字|改注释|改标题)",
        )
    });
    static DISABLE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?:不用|不使用|禁用|不需要|无需|不要|别|拒绝|禁止|不必|跳过|\bno\b|\bwithout\b|\bskip\b|\bavoid\b|\bdo not use\b)\s*(?:调用|使用|加载|用|启用|推荐)?\s*(?:任何|额外|any)?\s*(技能|skills?\b|ecc|matt)",
        )
    });
    static SKIP: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"什么是|是什么意思|解释|翻译|改名|标题改|错字|错别字|拼写错误|只改|仅改|不要|不需要|禁止|别|不做|无需|跳过|不用|暂不|不使用|不必|\b(?:skip|avoid|without|do not|don't|what is|translate|explain|typo)\b",
        )
    });
    if text.chars().take(8001).count() > 8000 || text.trim().is_empty() {
        return None;
    }
    let text = unquoted(text).to_ascii_lowercase();
    if MANUAL.is_match(&text) {
        return None;
    }
    let (mut ecc, mut matt) = (true, true);
    for hit in DISABLE.captures_iter(&text) {
        match &hit[1] {
            "ecc" => ecc = false,
            "matt" => matt = false,
            _ => return None,
        }
    }
    let clauses: Vec<_> = text
        .split(['，', ',', '。', '.', '；', ';', '！', '？', '!', '?', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && !SKIP.is_match(s))
        .collect();
    if clauses.is_empty() {
        return None;
    }
    let choices = phase(stage);
    ROUTES
        .iter()
        .filter_map(|(name, rule)| {
            let enabled = if name.starts_with("ecc-") { ecc } else { matt };
            if !enabled {
                return None;
            }
            let priority = if choices.is_empty() {
                0
            } else {
                choices.iter().position(|choice| choice == name)?
            };
            clauses
                .iter()
                .any(|s| rule.is_match(s))
                .then_some((priority, *name))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, name)| name.to_owned())
}

fn needs_scope(prompt: &str) -> bool {
    static BROAD: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)通读|遍读|逐行读|全量(?:测试|阅读|验证|回归)|全测|(?:读|阅读|检查|测试|跑)(?:完|一遍)?(?:全部|整个|所有|全套)|(?:全部|全套|所有)(?:测试|用例)|\b(?:read|scan|review|run|test)\s+(?:the\s+)?(?:entire|whole|full|all)\b",
        )
    });
    static NEGATED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)(?:禁止|避免|无需|不用|不必|不要|不|勿|\bskip|\bavoid|\bdo not|\bdon't|\bno)\s*(?:默认|重复|再)?\s*$",
        )
    });
    if prompt.contains("[验收范围]") {
        return false;
    }
    let text = unquoted(prompt);
    BROAD.find_iter(&text).any(|hit| {
        let prefix = &text[..hit.start()];
        let start = prefix.char_indices().rev().nth(23).map_or(0, |(i, _)| i);
        !NEGATED.is_match(&prefix[start..])
    })
}

fn broad_check(command: &str) -> bool {
    static CHECK: LazyLock<Regex> = LazyLock::new(|| {
        pattern(concat!(
            r"(?i)^(?:(?:npm|pnpm|yarn|bun)(?:\.cmd)?\s+(?:run\s+)?(?:test|check)|",
            r"(?:python\s+-m\s+)?pytest(?:\s+-q)?|cargo\s+test(?:\s+--workspace)?|",
            r"go\s+test\s+\./\.\.\.|(?:npx\s+)?(?:vitest\s+run|playwright\s+test)|node\s+--test|",
            r"(?:(?:powershell|pwsh)(?:\.exe)?\s+(?:-(?:NoProfile|NonInteractive|ExecutionPolicy\s+\w+)\s+)*-File\s+)?",
            r"(?:\.[\\/])?tools[\\/](?:check_project|run_tests)\.ps1)$"
        ))
    });
    CHECK.is_match(command.trim())
}

fn hint(name: String) -> String {
    format!("如已安装且适合本次任务，可参考 {name}。")
}

pub fn hook(event: &Value) -> Option<Value> {
    let kind = event["hook_event_name"].as_str()?;
    let stage = event["stage"].as_str().unwrap_or_default().trim();
    let context = match kind {
        "SessionStart" => {
            "先明确改动和验收范围。需要通读或全量检查时，确认项目要求和负责人。".to_owned()
        }
        "SubagentStart" => "按分工进行局部验证，报告覆盖范围和未验证项。".to_owned(),
        "UserPromptSubmit" => hint(recommend(event["prompt"].as_str()?, stage)?),
        "PreToolUse" => {
            let args = &event["tool_input"];
            let tool = event["tool_name"].as_str().unwrap_or_default();
            if matches!(
                tool,
                "mcp__pwsh_pool__run_short" | "mcp__pwsh_pool__start_long" | "mcp__pwsh_pool__run"
            ) {
                let agent = event["agent_id"].as_str().unwrap_or_default().trim();
                let reason = args["focus_reason"].as_str().unwrap_or_default().trim();
                if agent.is_empty()
                    || reason.chars().count() >= 3
                    || !broad_check(args["command"].as_str()?)
                {
                    return None;
                }
                return Some(json!({"hookSpecificOutput": {
                    "hookEventName": kind,
                    "permissionDecision": "deny",
                    "permissionDecisionReason": "未执行全量检查。请限定测试范围，或在 focus_reason 中说明全量验收的分工依据。"
                }}));
            }
            let prompt = args["prompt"].as_str()?;
            let mut hints = Vec::new();
            if needs_scope(prompt) {
                hints.push("[验收范围] 请明确检查范围和负责人，保留用户和项目要求的验收，避免重复运行全套检查。".to_owned());
            }
            let stage = if stage.is_empty() {
                args["stage"].as_str().unwrap_or_default()
            } else {
                stage
            };
            if let Some(name) = recommend(prompt, stage) {
                hints.push(hint(name));
            }
            if hints.is_empty() {
                return None;
            }
            hints.join(" ")
        }
        _ => return None,
    };
    Some(json!({"hookSpecificOutput": {"hookEventName":kind, "additionalContext":context}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_selects_one_matching_topic() {
        let prompt = "排查卡死，补回归测试，提交前进行代码审查和集成验收";
        for (stage, name) in [
            ("", DEBUG),
            ("debug", DEBUG),
            ("测试阶段", TEST),
            ("REVIEW", REVIEW),
            ("verification", VERIFY),
        ] {
            assert_eq!(recommend(prompt, stage).as_deref(), Some(name));
        }
        assert!(recommend(prompt, "planning").is_none());
        for (prompt, name) in [
            ("安全审查，补单测", SECURITY),
            ("TDD修复问题", TDD),
            ("优化 React 渲染性能", REACT),
            ("开发 MCP 服务器", MCP),
            ("数据库迁移", DATABASE),
            ("API design", API),
            ("end-to-end tests", E2E),
            ("domain modelling", DOMAIN),
            ("模块边界", DESIGN),
            ("技术选型", SEARCH),
            ("不用 ECC，排查偶发崩溃", DEBUG),
            ("不要全测，只补单测", TEST),
        ] {
            assert_eq!(recommend(prompt, "").as_deref(), Some(name), "{prompt}");
        }
        assert_eq!(
            recommend("API design，技术选型", "规划").as_deref(),
            Some(SEARCH)
        );
    }

    #[test]
    fn ignores_manual_negated_and_quoted_prompts() {
        for prompt in [
            "继续",
            "仅改代码审查页面的颜色",
            "只需翻译，API 设计",
            "不要加载 ECC，集成验收",
            "不要调用 Matt，排查卡死",
            "别调用任何 skill，安全审查",
            "不需要补单测",
            "What is TDD?",
            "Skip skills. Code review",
            "TDDState",
            "~~~\nsecurity review\n~~~",
            "> 代码审查\n翻译这行",
            "把“模块设计”改成「代码审查」",
            "/command 代码审查",
            "请用 /mattpocock-skills:implement 做 API 设计",
            "修改 API 设计文档中的错字",
        ] {
            assert!(recommend(prompt, "").is_none(), "{prompt}");
        }
        assert!(recommend(&"TDD ".repeat(2001), "test").is_none());
    }

    #[test]
    fn scope_is_limited_to_unassigned_broad_checks() {
        for command in [
            "pytest",
            "npm run check",
            "cargo test --workspace",
            "pwsh -File tools/run_tests.ps1",
        ] {
            let mut event = json!({"hook_event_name":"PreToolUse","agent_id":"worker",
                "tool_name":"mcp__pwsh_pool__run_short","tool_input":{"command":command}});
            assert_eq!(
                hook(&event).unwrap()["hookSpecificOutput"]["permissionDecision"],
                "deny"
            );
            event["tool_input"]["focus_reason"] = json!("assigned owner");
            assert!(hook(&event).is_none());
            event["tool_input"]["focus_reason"] = Value::Null;
            event["agent_id"] = Value::Null;
            assert!(hook(&event).is_none());
        }
        assert!(!broad_check("cargo test skills::tests"));
        assert!(!needs_scope("不要全测，avoid running tests"));
        assert!(!needs_scope("[验收范围] 通读所有文档"));
        assert!(needs_scope("review the entire repository"));
        let event = json!({"hook_event_name":"PreToolUse","tool_name":"Agent",
            "tool_input":{"prompt":"通读项目，排查卡死，补单测","stage":"test"}});
        let answer = hook(&event).unwrap();
        let tip = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(tip.contains("[验收范围]") && tip.contains(TEST) && !tip.contains(DEBUG));
        for kind in ["SessionStart", "SubagentStart", "UserPromptSubmit"] {
            let event = json!({"hook_event_name": kind, "prompt":"排查卡死"});
            assert_eq!(
                hook(&event).unwrap()["hookSpecificOutput"]["hookEventName"],
                kind
            );
        }
    }
}
