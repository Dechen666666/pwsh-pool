//! Process-local evidence hints. No commands, graph rebuilds, or source contents.
use crate::guard::{flagged, successful};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::{LazyLock, Mutex},
    time::Instant,
};

type Paths = BTreeSet<String>;
type Links = BTreeMap<String, Paths>;
const LIMIT: usize = 32;

#[derive(Default)]
struct Scope {
    touched: Option<Instant>,
    links: Links,
    suggestions: Links,
    observed: Paths,
    pending: BTreeMap<String, Check>,
    failures: Paths,
    manual: Paths,
    limited: bool,
}

#[derive(Default)]
struct Check {
    auxiliary: bool,
    targets: Paths,
    stale: bool,
}

static SCOPES: LazyLock<Mutex<HashMap<String, Scope>>> = LazyLock::new(Default::default);

fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn normalized(s: &str) -> String {
    s.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn changed(name: &str, a: &Value, b: &Value) -> Paths {
    if a["preview"] == true
        || b["verified"] != true
        || !match name {
            "batch_edit" => b["ok"] == true || b["receipt"].is_string(),
            "edit_and_check" => b["edited"] == true,
            _ => false,
        }
    {
        return Paths::new();
    }
    let written = rows(&b["written"]);
    let paths = if written.is_empty() {
        rows(&a["edits"])
    } else {
        written
    };
    paths
        .iter()
        .filter_map(|item| item.as_str().or_else(|| item["path"].as_str()))
        .filter_map(|s| crate::context::rel(s).ok())
        .filter(|path| !matches!(path.rsplit('.').next(), Some("md" | "rst" | "adoc" | "txt")))
        .take(LIMIT + 1)
        .collect()
}

// Probe known names only, never recurse into a workspace or follow a junction.
fn exists(root: &Path, name: &str) -> bool {
    let mut path = root.to_path_buf();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let Ok(meta) = path.symlink_metadata() else {
            return false;
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        if meta.is_symlink() || (parts.peek().is_none() && !meta.is_file()) {
            return false;
        }
    }
    true
}

fn discover(root: &Path, source: &str) -> Paths {
    let Some((base, ext)) = source.rsplit_once('.') else {
        return Paths::new();
    };
    let (parent, stem) = base.rsplit_once('/').unwrap_or(("", base));
    if stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with(".test")
        || stem.ends_with(".spec")
        || (ext != "gd"
            && parent
                .split('/')
                .any(|s| matches!(s, "tests" | "__tests__")))
    {
        return Paths::from([source.to_owned()]);
    }
    let dirs = if ext == "gd" {
        let tests = if source.starts_with("game/") {
            "game/tests"
        } else {
            "tests"
        };
        vec![
            format!("{tests}/unit"),
            tests.into(),
            format!("{tests}/integration"),
        ]
    } else {
        vec!["tests".into(), "tests/unit".into(), parent.into()]
    };
    let names = match ext {
        "js" | "ts" | "tsx" | "jsx" => {
            vec![format!("{stem}.test.{ext}"), format!("{stem}.spec.{ext}")]
        }
        "rs" => vec![
            format!("{stem}.rs"),
            format!("test_{stem}.rs"),
            format!("{stem}_test.rs"),
        ],
        "go" => vec![format!("{stem}_test.go")],
        _ => vec![format!("test_{stem}.{ext}")],
    };
    let mut found = Paths::new();
    for dir in dirs {
        for name in &names {
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if path != source && exists(root, &path) {
                found.insert(path);
            }
        }
    }
    found
}

fn risk(path: &str) -> Option<&'static str> {
    let path = normalized(path);
    if ["save", "persist", "migration", "存档"]
        .iter()
        .any(|s| path.contains(s))
    {
        Some("存档变更需核对旧档迁移、写入与重载，使用隔离夹具。")
    } else if [
        "api/",
        "protocol",
        "interface",
        "public/",
        "autoload/",
        "voyage_service.gd",
        "settings_service.gd",
        "voyage_model.gd",
        "project.godot",
        "schema",
    ]
    .iter()
    .any(|s| path.contains(s))
    {
        Some("核对调用方、存档兼容与集成路径，项目要求的全量验收不可省略。")
    } else {
        None
    }
}

fn mentions(text: &str, path: &str) -> bool {
    text.split([
        ' ', '\t', '\r', '\n', '"', '\'', ',', '=', '(', ')', '[', ']',
    ])
    .map(|s| {
        s.trim_start_matches("./")
            .trim_start_matches("res://")
            .trim_end_matches(':')
    })
    .any(|s| {
        s == path
            || path.strip_prefix("game/") == Some(s)
            || (path.starts_with("game/tests/") && path.rsplit('/').next() == Some(s))
    })
}

impl Scope {
    fn invalidate(&mut self) {
        self.observed.clear();
        self.failures.clear();
        self.manual.clear();
        for job in self.pending.values_mut() {
            job.stale = true;
        }
    }

    fn edit(&mut self, discovered: Links) {
        self.invalidate();
        for (path, tests) in discovered {
            if self.links.len() >= LIMIT && !self.links.contains_key(&path) {
                self.limited = true;
                continue;
            }
            self.links.insert(path, tests);
        }
    }

    fn suggest(&mut self, paths: Paths, tests: Paths) {
        for path in paths {
            // A graph result is a union, not evidence that each test covers every file.
            if self.suggestions.len() < LIMIT || self.suggestions.contains_key(&path) {
                self.suggestions.insert(path, tests.clone());
            }
        }
    }

    fn launch(&mut self, a: &Value, result: &Value, id: &Value, scoped: bool) -> bool {
        let cmd = normalized(a["command"].as_str().unwrap_or("").trim());
        let auxiliary = !scoped
            && !crate::guard::is_check(&cmd)
            && !cmd.contains("run_tests_fast.ps1")
            && !cmd.contains("voyage_run.ps1")
            && !cmd.contains("--headless");
        if auxiliary && result["running"] != true && result["queued"] != true {
            return false;
        }
        if result["executed"] == false
            || cmd.contains("-listonly")
            || cmd.contains("--collect-only")
        {
            return false;
        }
        let targets = self
            .links
            .values()
            .flatten()
            .filter(|p| mentions(&cmd, &normalized(p)))
            .cloned()
            .collect();
        let check = Check {
            auxiliary,
            targets,
            stale: false,
        };
        if result["running"] == true || result["queued"] == true {
            if let Some(job) = id
                .as_str()
                .filter(|j| j.len() <= 128 && self.pending.len() < LIMIT)
            {
                self.pending.insert(job.to_owned(), check);
            } else {
                self.limited = true;
            }
        } else {
            self.complete(check, result);
        }
        true
    }

    fn complete(&mut self, check: Check, r: &Value) {
        if check.auxiliary {
            return;
        }
        if check.stale {
            self.manual.insert("输入已变，旧任务结果仅供参考".into());
            return;
        }
        let targets = check.targets;
        if r["exit_code"].as_i64().is_some_and(|code| code != 0)
            || r["status"] == "failed"
            || r["cancelled"] == true
            || r["timed_out"] == true
            || r["job_timed_out"] == true
        {
            if targets.is_empty() {
                self.failures.insert("检查失败，需核对范围".into());
            }
            for target in targets {
                self.observed.remove(&target);
                self.failures.insert(target);
            }
            return;
        }
        // A zero exit without explicit test output proves no particular test ran.
        let output = normalized(r["stdout"].as_str().unwrap_or(""));
        let clean = successful(r)
            && r["verified"] != false
            && !matches!(
                r["status"].as_str(),
                Some("partial" | "unknown" | "blocked")
            )
            && ![
                "stderr",
                "excerpted",
                "stdout_tail",
                "stderr_tail",
                "cached",
                "reused",
            ]
            .iter()
            .any(|k| flagged(&r[*k]));
        if targets.is_empty() {
            self.manual.insert("核对已有检查的实际范围与断言".into());
        }
        for path in targets {
            let test = normalized(&path);
            let explicit = clean
                && output.lines().any(|line| {
                    mentions(line, &test)
                        && (line.trim_start().starts_with("pass ")
                            || line.split_whitespace().last() == Some("passed"))
                });
            if explicit {
                self.failures.remove(&path);
                self.manual.remove(&path);
                self.observed.insert(path);
            } else {
                self.manual.insert(path);
            }
        }
    }

    fn collect(&mut self, id: &str, r: &Value) -> bool {
        if !self.pending.contains_key(id) {
            return false;
        }
        if r["event"] == "timeout"
            || r["event"] == "file"
            || r["event"] == "log"
            || r["running"] == true
            || r["queued"] == true
        {
            return true;
        }
        let failed = r["exit_code"].as_i64().is_some_and(|code| code != 0)
            || r["status"] == "failed"
            || r["cancelled"] == true
            || r["timed_out"] == true
            || r["job_timed_out"] == true;
        if !failed
            && (r["event"] == "job"
                || r["truncated"] == true
                || r["status"] == "partial"
                || !r["exit_code"].is_number())
        {
            self.manual.insert(format!("取原任务完整结果 {id}"));
            return true;
        }
        self.manual.remove(&format!("取原任务完整结果 {id}"));
        if let Some(check) = self.pending.remove(id) {
            self.complete(check, r);
        }
        true
    }

    fn report(&self, ledger: &Value) -> Value {
        let mut manual = self.manual.clone();
        let mut missing = Paths::new();
        let mut tests = Paths::new();
        let mut risks = BTreeSet::new();
        let mut running = Vec::new();
        let mut in_flight = Paths::new();
        for (id, check) in &self.pending {
            if !manual.contains(&format!("取原任务完整结果 {id}")) {
                running.push(id);
                if !check.stale && !check.auxiliary {
                    in_flight.extend(check.targets.iter().cloned());
                }
            }
        }
        let reported: Paths = rows(&ledger["state"]["requirements"])
            .iter()
            .filter(|r| r["status"] == "passed" && r["evidence"].is_string())
            .flat_map(|r| rows(&r["paths"]))
            .filter_map(Value::as_str)
            .map(normalized)
            .collect();
        for (path, candidates) in &self.links {
            tests.extend(candidates.iter().cloned());
            if let Some(extra) = self.suggestions.get(path) {
                tests.extend(extra.iter().cloned());
            }
            if reported.contains(&normalized(path)) {
                continue;
            }
            if let Some(hint) = risk(path) {
                risks.insert(hint);
            }
            if candidates.is_empty() {
                manual.insert(path.clone());
            } else if !candidates.iter().any(|p| {
                self.observed.contains(p)
                    || in_flight.contains(p)
                    || self.failures.contains(p)
                    || manual.contains(p)
            }) {
                missing.insert(path.clone());
            }
        }
        if self.limited {
            manual.insert("记录已达上限，按变更范围核对遗漏".into());
        }
        let (status, next) = if !self.failures.is_empty() {
            ("failed", "核对失败日志，只修阻塞项，勿原样重跑。")
        } else if !running.is_empty() {
            ("running", "后台检查中。先核对未覆盖断言或接口，不改输入。无独立工作再用原 job_id 等待或 collect_jobs，勿重交。")
        } else if !manual.is_empty() || !risks.is_empty() {
            (
                "review",
                "先核对现有证据、断言或缺少映射的文件，只补必要验证。",
            )
        } else if !missing.is_empty() {
            (
                "missing",
                "先核对现有证据，按缺口选最小局部检查，勿盲跑全套。",
            )
        } else {
            ("evidence", "已有关联证据，确认必验范围后收尾，不重复跑。")
        };
        let mut out = json!({"status":status,"next":next});
        for (key, set) in [
            ("tests", &tests),
            ("missing", &missing),
            ("failed", &self.failures),
            ("manual", &manual),
            ("observed", &self.observed),
        ] {
            if !set.is_empty() {
                out[key] = json!(set.iter().take(6).collect::<Vec<_>>());
                if set.len() > 6 {
                    out["omitted"][key] = json!(set.len() - 6);
                }
            }
        }
        if !running.is_empty() {
            out["running"] = json!(running);
            out["background_work"] = json!({
                "uncovered":missing.iter().take(4).collect::<Vec<_>>(),
                "action":"先核对未覆盖项与测试断言，只并行无共享输入输出冲突的必要检查。无独立项则等通知，不轮询。"
            });
        }
        if !risks.is_empty() {
            out["risks"] = json!(risks);
        }
        out
    }
}

fn attach(b: &mut Value, report: Value) {
    if report["status"] != "evidence" && b["finish"]["action"] == "deliver" {
        b["finish"] = json!({"action":"review_verification","hint":report["next"]});
    }
    b["verification"] = report;
}

pub(crate) fn observe(name: &str, a: &Value, b: &mut Value) {
    if !b.is_object() {
        return;
    }
    if matches!(name, "job" | "collect_jobs" | "wait_for" | "cancel_job") {
        if a["action"] == "log" {
            return;
        }
        let replies = if name == "collect_jobs" {
            rows(&b["jobs"])
        } else {
            std::slice::from_ref(&*b)
        };
        let Ok(mut scopes) = SCOPES.lock() else {
            return;
        };
        let mut reports = Vec::new();
        for scope in scopes.values_mut() {
            let mut found = false;
            for r in replies {
                if let Some(id) = r["job_id"].as_str().or_else(|| a["job_id"].as_str()) {
                    found |= scope.collect(id, r);
                }
            }
            if found {
                scope.touched = Some(Instant::now());
                reports.push(scope.report(&Value::Null));
            }
        }
        if reports.len() == 1 {
            attach(b, reports.remove(0));
        } else if !reports.is_empty() {
            attach(
                b,
                json!({"status":"review","scopes":reports,"next":"按项目分别核对原任务结果。"}),
            );
        }
        return;
    }
    if !matches!(
        name,
        "batch_edit"
            | "edit_and_check"
            | "start_long"
            | "run_short"
            | "run_batch"
            | "task_state"
            | "change_impact"
    ) {
        return;
    }
    let Some(cwd) = a["cwd"].as_str() else { return };
    let key = normalized(cwd);
    let paths = changed(name, a, b);
    let root = Path::new(cwd);
    // Filesystem work is bounded to changed paths and runs outside the state lock.
    let discovered: Links = paths
        .iter()
        .take(LIMIT)
        .map(|p| (p.clone(), discover(root, p)))
        .collect();
    let Ok(mut scopes) = SCOPES.lock() else {
        return;
    };
    scopes.retain(|_, s| {
        !s.pending.is_empty() || s.touched.is_some_and(|t| t.elapsed().as_secs() < 1800)
    });
    if !scopes.contains_key(&key) {
        if paths.is_empty() && name != "change_impact" {
            return;
        }
        if scopes.len() >= LIMIT {
            if let Some(old) = scopes
                .iter()
                .min_by_key(|(_, s)| (!s.pending.is_empty(), s.touched))
                .map(|(k, _)| k.clone())
            {
                scopes.remove(&old);
            }
        }
    }
    let game_root = key.ends_with("/game");
    let scope = scopes.entry(key).or_default();
    scope.touched = Some(Instant::now());
    if name == "change_impact" && b["ok"] == true {
        let prefix = if b["root"] == "game/" && !game_root {
            "game/"
        } else {
            ""
        };
        let resolve = |list: &Value| -> Paths {
            rows(list)
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|s| crate::context::rel(s).ok())
                .map(|p| format!("{prefix}{p}"))
                .take(LIMIT)
                .collect()
        };
        scope.suggest(
            resolve(&b["impact"]["changed"]),
            resolve(&b["selection"]["tests"]),
        );
        return;
    }
    if !paths.is_empty() {
        scope.limited |= paths.len() > LIMIT;
        scope.edit(discovered);
    }
    if scope.links.is_empty() {
        return;
    }
    let show = match name {
        "batch_edit" => !paths.is_empty(),
        "edit_and_check" if !paths.is_empty() => {
            if b["check_started"] == true {
                scope.launch(a, &b["check"], &b["job_id"], true);
            }
            true
        }
        "run_short" | "start_long" => scope.launch(a, b, &b["job_id"], false),
        "run_batch" => {
            let mut any = false;
            for (arg, result) in rows(&a["commands"]).iter().zip(rows(&b["results"])) {
                any |= scope.launch(arg, result, &result["job_id"], false);
            }
            any
        }
        "task_state" if b["ok"] == true => {
            if a["action"] == "invalidate" || !rows(&b["stale_ids"]).is_empty() {
                scope.invalidate();
            }
            true
        }
        _ => false,
    };
    if show {
        let report = scope.report(b);
        attach(b, report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "game/scripts/voyage_runner.gd";
    const TEST: &str = "game/tests/unit/test_voyage_runner.gd";

    fn example() -> Scope {
        let mut s = Scope::default();
        s.edit(Links::from([(SOURCE.into(), Paths::from([TEST.into()]))]));
        s
    }

    fn launch(s: &mut Scope) {
        let a = json!({"command":format!("tools/run_tests_fast.ps1 -Tests {TEST}")});
        assert!(s.launch(&a, &json!({"running":true}), &json!("j"), false));
    }

    #[test]
    fn verified_edits_are_distinct_from_passing_checks() {
        let a = json!({"edits":[{"path":SOURCE}]});
        assert!(changed("batch_edit", &a, &json!({"verified":false})).is_empty());
        let b = json!({"ok":false,"verified":true,"edited":true});
        assert!(changed("edit_and_check", &a, &b).contains(SOURCE));
        let mut b = json!({"finish":{"action":"deliver"}});
        attach(&mut b, example().report(&Value::Null));
        assert_eq!(b["finish"]["action"], "review_verification");
        assert_eq!(b["verification"]["status"], "missing");
    }

    #[test]
    fn wait_tail_and_truncated_output_do_not_prove_coverage() {
        let mut s = example();
        launch(&mut s);
        assert_eq!(s.report(&Value::Null)["running"][0], "j");
        assert!(s.collect("j", &json!({"event":"job","running":false,"exit_code":0})));
        assert_eq!(s.report(&Value::Null)["status"], "review");
        s.collect(
            "j",
            &json!({"exit_code":0,"stdout":format!("PASS {TEST}"),"truncated":true}),
        );
        assert!(s.observed.is_empty());
        s.collect(
            "j",
            &json!({"verified":true,"exit_code":0,"stdout":format!("PASS {TEST}")}),
        );
        assert!(s.observed.contains(TEST));
        assert_eq!(s.report(&Value::Null)["status"], "evidence");
    }

    #[test]
    fn input_change_or_bare_exit_is_not_evidence() {
        let mut s = example();
        launch(&mut s);
        s.invalidate();
        s.collect("j", &json!({"exit_code":0,"stdout":format!("PASS {TEST}")}));
        assert!(s.observed.is_empty());
        launch(&mut s);
        s.collect("j", &json!({"exit_code":0}));
        assert!(s.observed.is_empty());
        launch(&mut s);
        s.collect("j", &json!({"exit_code":1}));
        assert_eq!(s.report(&Value::Null)["status"], "failed");
    }

    #[test]
    fn broad_graph_hints_cannot_erase_missing_coverage() {
        let mut s = example();
        s.links.insert("src/other.rs".into(), Paths::new());
        s.suggest(
            s.links.keys().cloned().collect(),
            Paths::from([TEST.into()]),
        );
        launch(&mut s);
        s.collect("j", &json!({"exit_code":0,"stdout":format!("PASS {TEST}")}));
        assert_eq!(s.report(&Value::Null)["manual"][0], "src/other.rs");
        launch(&mut s);
        s.collect("j", &json!({"exit_code":1,"truncated":true}));
        assert_eq!(s.report(&Value::Null)["status"], "failed");
    }

    #[test]
    fn names_match_exact_file_and_classify_shared_risks() {
        assert!(mentions("res://tests/unit/test_voyage_runner.gd", TEST));
        assert!(!mentions("game/tests/unit/test_voyage_runner.gd.bak", TEST));
        assert!(risk("game/save_manager.gd").is_some());
        assert!(risk("packages/protocol/types.ts").is_some());
    }
}
