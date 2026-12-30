//! Bounded static impact estimates and local test recommendations. Never executes tests.
use crate::transaction::fold;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

fn strings<'a>(a: &'a Value, key: &str, limit: usize) -> Result<Vec<&'a str>, String> {
    let Some(v) = a.get(key) else {
        return Ok(Vec::new());
    };
    let items = v
        .as_array()
        .filter(|l| l.len() <= limit)
        .ok_or_else(|| format!("Invalid {key}"))?;
    items
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|s| s.chars().count() <= 360)
                .ok_or_else(|| format!("Invalid {key}"))
        })
        .collect()
}

fn graph_path(path: &str) -> Option<String> {
    crate::context::rel(path.strip_prefix("./").unwrap_or(path)).ok()
}

pub fn run(a: &Value) -> Result<Value, String> {
    let fields = ["cwd", "paths", "symbols", "available", "depth", "required"];
    if a.as_object()
        .ok_or("Expected object")?
        .keys()
        .any(|k| !fields.contains(&k.as_str()))
    {
        return Err("Unexpected input".into());
    }
    let cwd = Path::new(a["cwd"].as_str().ok_or("Expected cwd")?);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err("Expected an absolute existing project directory".into());
    }
    let cwd = cwd.canonicalize().map_err(|_| "Cannot resolve cwd")?;
    let game = crate::graph::game().ok().is_some_and(|dir| {
        [dir.parent(), Some(dir.as_path())]
            .into_iter()
            .flatten()
            .any(|root| root.canonicalize().is_ok_and(|p| p == cwd))
    });
    let relative = |s: &str| -> Result<String, String> {
        let path = crate::context::rel(s)?;
        if game {
            if let Some(p) = path.strip_prefix("game/") {
                return Ok(p.to_owned());
            }
        }
        Ok(path)
    };
    let paths: BTreeSet<String> = strings(a, "paths", 32)?
        .into_iter()
        .map(relative)
        .collect::<Result<_, _>>()?;
    let names: BTreeSet<_> = strings(a, "symbols", 16)?
        .into_iter()
        .map(|name| name.trim().trim_end_matches("()"))
        .collect();
    let mut tests: BTreeSet<_> = strings(a, "available", 512)?
        .into_iter()
        .map(relative)
        .collect::<Result<_, _>>()?;
    let depth = match a.get("depth") {
        None => 2,
        Some(v) => v
            .as_u64()
            .filter(|d| (1..=3).contains(d))
            .ok_or("Use depth 1-3")?,
    };
    let required = match a.get("required") {
        None => false,
        Some(v) => v.as_bool().ok_or("Expected boolean required")?,
    };
    if (paths.is_empty() && names.is_empty()) || names.contains("") {
        return Err("Expected paths or nonempty symbols".into());
    }

    let input = Path::new(a["cwd"].as_str().ok_or("Expected cwd")?);
    let graph = if game {
        crate::graph::data().ok()
    } else if crate::auto_graph::available(input)
        .and_then(|p| p.canonicalize().ok())
        .as_ref()
        == Some(&cwd)
    {
        crate::auto_graph::fetch(input, std::time::Duration::from_millis(380)).ok()
    } else {
        None
    };
    let graph = graph.as_deref().unwrap_or(&Value::Null);
    if a.get("available").is_none() {
        for node in graph["nodes"].as_array().into_iter().flatten() {
            if let Some(p) = node["source_file"].as_str().and_then(graph_path) {
                if p.starts_with("tests/")
                    || p.contains("/tests/")
                    || p.contains(".test.")
                    || p.contains(".spec.")
                {
                    tests.insert(p);
                }
            }
        }
    }
    Ok(report(graph, paths, names, depth, tests, required, game))
}

fn report(
    graph: &Value,
    paths: BTreeSet<String>,
    names: BTreeSet<&str>,
    depth: u64,
    tests: BTreeSet<String>,
    required: bool,
    game: bool,
) -> Value {
    let mut impact = analyze(graph, paths, names, depth);
    if graph["partial"] == true {
        impact["uncertain"] = json!(true);
    }
    // Match against every affected file before bounding the response.
    let mut selection = select(&impact, &tests, required);
    let mut omitted = BTreeMap::new();
    if selection["tests"].as_array().unwrap().len() > REPORT_LIMIT {
        selection["gaps"].as_array_mut().unwrap().push(json!(
            "候选测试未全部列出，按改动模块缩小范围，核对遗漏项后再判断覆盖。"
        ));
    }
    for part in [&mut impact, &mut selection] {
        for (key, value) in part.as_object_mut().unwrap() {
            let cap = if key == "evidence" { 6 } else { REPORT_LIMIT };
            if let Some(items) = value.as_array_mut() {
                if items.len() > cap {
                    omitted.insert(key.clone(), items.len() - cap);
                    items.truncate(cap);
                }
            }
        }
    }
    let partial = impact["uncertain"] == true || !omitted.is_empty();
    json!({
        "ok":true, "status":if partial {"partial"} else {"completed"},
        "root":if game {"game/"} else {"./"}, "impact":impact, "selection":selection,
        "omitted":omitted, "executed_tests":false
    })
}

#[derive(Hash, Eq, PartialEq)]
enum Id<'a> {
    Label(&'a str),
    Number(i128),
}

fn id(v: &Value) -> Option<Id<'_>> {
    if let Some(s) = v.as_str() {
        return Some(Id::Label(s));
    }
    v.as_i64()
        .map(i128::from)
        .or_else(|| v.as_u64().map(i128::from))
        .map(Id::Number)
}

struct Node<'a> {
    path: String,
    label: &'a str,
    incoming: Vec<(Option<usize>, &'a Value)>,
    outgoing: Vec<(Option<usize>, &'a Value)>,
}

fn index(graph: &Value) -> Vec<Node<'_>> {
    let mut ids = HashMap::new();
    let mut nodes = Vec::new();
    for row in graph["nodes"].as_array().into_iter().flatten() {
        let Some(key) = id(&row["id"]) else { continue };
        let Some(path) = row["source_file"].as_str().and_then(graph_path) else {
            continue;
        };
        let node = Node {
            path,
            label: row["label"]
                .as_str()
                .unwrap_or_default()
                .trim_end_matches("()"),
            incoming: Vec::new(),
            outgoing: Vec::new(),
        };
        let i = *ids.entry(key).or_insert(nodes.len());
        if i == nodes.len() {
            nodes.push(node);
        } else {
            nodes[i] = node;
        }
    }
    for link in graph["links"].as_array().into_iter().flatten() {
        let relation = link["relation"].as_str().unwrap_or_default();
        if relation.eq_ignore_ascii_case("contains")
            || relation.eq_ignore_ascii_case("semantically_similar")
        {
            continue;
        }
        let Some(src) = id(link.get("_src").unwrap_or(&link["source"])) else {
            continue;
        };
        let Some(dst) = id(link.get("_tgt").unwrap_or(&link["target"])) else {
            continue;
        };
        let src = ids.get(&src).copied();
        let dst = ids.get(&dst).copied();
        if let Some(i) = src {
            nodes[i].outgoing.push((dst, link));
        }
        if let Some(i) = dst {
            nodes[i].incoming.push((src, link));
        }
    }
    nodes
}

#[derive(Default)]
struct Evidence {
    edges: Vec<Value>,
    skipped: usize,
    inferred: bool,
}

impl Evidence {
    fn record(
        &mut self,
        src: &Node<'_>,
        dst: &Node<'_>,
        edge: &Value,
        depth: u64,
        direction: &str,
    ) {
        let confidence = edge["confidence"]
            .as_str()
            .unwrap_or_default()
            .to_uppercase();
        self.inferred |= matches!(confidence.as_str(), "INFERRED" | "AMBIGUOUS");
        if self.edges.len() >= 48 {
            self.skipped += 1;
            return;
        }
        let relation = edge["relation"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        self.edges.push(json!({
            "source":src.path, "target":dst.path, "source_symbol":src.label, "target_symbol":dst.label,
            "depth":depth, "direction":direction, "relation":relation, "confidence":confidence
        }));
    }
}

fn analyze(
    graph: &Value,
    mut changed: BTreeSet<String>,
    names: BTreeSet<&str>,
    depth: u64,
) -> Value {
    let nodes = index(graph);
    let mut scoped = HashSet::new();
    let mut matched = HashSet::new();
    let mut counts = HashMap::new();
    for n in &nodes {
        if changed.is_empty() || changed.contains(&n.path) {
            scoped.insert(n.path.as_str());
            if names.contains(n.label) {
                matched.insert(n.path.as_str());
                *counts.entry(n.label).or_insert(0) += 1;
            }
        }
    }
    let mut warnings = Vec::new();
    if nodes.is_empty() {
        warnings.push("No indexed files available");
    }
    if changed.iter().any(|p| !scoped.contains(p.as_str())) {
        warnings.push("Some changed files are missing from the graph");
    }
    if counts.len() < names.len() {
        warnings.push("Some symbols have no exact match in scope");
    }
    if counts.values().any(|&n| n > 1) {
        warnings.push("Ambiguous symbol; all matching definitions included");
    }
    changed.extend(matched.iter().map(|s| s.to_string()));

    // Search callers by node ID. Matching a method must not implicate its siblings.
    let mut seen = vec![false; nodes.len()];
    let mut seeds = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        if changed.contains(&n.path)
            && (!matched.contains(n.path.as_str()) || names.contains(n.label))
        {
            seeds.push(i);
            seen[i] = true;
        }
    }
    let mut queue: VecDeque<_> = seeds.iter().map(|&i| (i, 0)).collect();
    let mut affected = BTreeSet::new();
    let mut callers = BTreeSet::new();
    let mut dependencies = BTreeSet::new();
    let mut evidence = Evidence::default();
    let mut unresolved = false;
    let mut beyond = false;
    while let Some((i, distance)) = queue.pop_front() {
        for &(src, edge) in &nodes[i].incoming {
            let Some(src) = src else {
                unresolved = true;
                continue;
            };
            if seen[src] {
                continue;
            }
            if distance >= depth {
                beyond = true;
                continue;
            }
            seen[src] = true;
            queue.push_back((src, distance + 1));
            let caller = &nodes[src];
            if !changed.contains(&caller.path) {
                affected.insert(&caller.path);
                if distance == 0 {
                    callers.insert(&caller.path);
                }
            }
            evidence.record(caller, &nodes[i], edge, distance + 1, "dependent");
        }
    }
    // Dependencies provide context, never an entry into unrelated callers.
    for i in seeds {
        for &(dst, edge) in &nodes[i].outgoing {
            let Some(dst) = dst else {
                unresolved = true;
                continue;
            };
            let dep = &nodes[dst];
            if !changed.contains(&dep.path) {
                dependencies.insert(&dep.path);
                evidence.record(&nodes[i], dep, edge, 1, "dependency");
            }
        }
    }
    if beyond {
        warnings.push("Depth limit reached with more upstream nodes");
    }
    if unresolved {
        warnings.push("Some related nodes are unresolved");
    }
    if evidence.inferred {
        warnings.push("Includes inferred or ambiguous links");
    }
    if graph["engine"] == "rust-static" {
        warnings.push("Static fallback graph. Verify references and dynamic dependencies.");
    }
    if graph.as_object().is_none_or(|g| g.is_empty()) {
        warnings.push("No current graph. Confirm references before relying on filename matches.");
    }
    let mut reasons = vec![format!(
        "{} direct dependent files, {} total within depth {depth}",
        callers.len(),
        affected.len()
    )];
    let shared = changed.iter().any(|s| {
        s == "project.godot"
            || s.split('/')
                .any(|part| part.eq_ignore_ascii_case("autoload"))
    });
    if shared {
        reasons.push("Project configuration or autoload may have global effects".into());
    }
    let uncertain = !warnings.is_empty();
    reasons.extend(warnings.into_iter().map(str::to_owned));
    let risk = if shared || affected.len() >= 5 {
        "high"
    } else if uncertain || !affected.is_empty() || changed.len() > 1 {
        "medium"
    } else {
        "low"
    };
    json!({
        "changed":changed, "affected":affected, "risk":risk, "reasons":reasons,
        "uncertain":uncertain, "direct_dependents":callers, "dependencies":dependencies,
        "evidence":evidence.edges, "omitted_evidence":evidence.skipped
    })
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn stem(path: &str) -> String {
    let leaf = path.rsplit('/').next().unwrap();
    let raw = leaf.rsplit_once('.').map_or(leaf, |(name, _)| name);
    let mut key = String::new();
    let mut boundary = false;
    for c in raw.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !key.ends_with('_') {
                key.push('_');
            }
        } else {
            if boundary && c.is_ascii_uppercase() {
                key.push('_');
            }
            key.push(c);
        }
        boundary = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    fold(&key)
}

fn subject(stem: &str) -> &str {
    let base = ["test_", "tests_", "spec_", "specs_"]
        .iter()
        .find_map(|s| stem.strip_prefix(*s))
        .unwrap_or(stem);
    ["_test", "_tests", "_spec", "_specs"]
        .iter()
        .find_map(|s| base.strip_suffix(*s))
        .unwrap_or(base)
}

fn near<'a>(source: &str, candidates: &[&'a str]) -> Vec<&'a str> {
    if candidates.len() < 2 {
        return candidates.to_vec();
    }
    let dirs = |p: &str| {
        fold(directory(p))
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<HashSet<_>>()
    };
    let folders = dirs(source);
    let mut best = 0;
    let mut matches = Vec::new();
    for &path in candidates {
        let score = folders.intersection(&dirs(path)).count();
        if score > best {
            matches.clear();
            best = score;
        }
        if score == best {
            matches.push(path);
        }
    }
    if matches
        .windows(2)
        .any(|pair| directory(pair[0]) != directory(pair[1]))
    {
        matches.clear();
    }
    matches
}

const REPORT_LIMIT: usize = 12;

fn select(impact: &Value, tests: &BTreeSet<String>, required: bool) -> Value {
    let mut index = HashMap::<String, Vec<&str>>::new();
    for test in tests {
        index
            .entry(subject(&stem(test)).to_owned())
            .or_default()
            .push(test);
    }
    let lookup = |key: &str| index.get(key).map(Vec::as_slice).unwrap_or_default();
    let changed = impact["changed"].as_array().unwrap();
    let affected = impact["affected"].as_array().unwrap();
    let mut chosen = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut gaps = Vec::new();
    let mut sources = Vec::new();
    let mut missing = false;
    for (i, p) in changed.iter().chain(affected).enumerate() {
        let path = p.as_str().unwrap();
        let lower = fold(path);
        let key = stem(path);
        if tests.contains(path) {
            chosen.push(path);
        } else if [".md", ".rst", ".txt", ".adoc"]
            .iter()
            .any(|ext| lower.ends_with(*ext))
        {
            continue;
        } else if subject(&key) != key
            || directory(&lower)
                .split('/')
                .any(|s| matches!(s, "test" | "tests" | "__tests__" | "spec" | "specs"))
        {
            missing = true;
            gaps.push(format!("变更或受影响的测试未出现在可用清单中：{path}"));
        } else {
            sources.push((path, key, i < changed.len()));
        }
    }
    if !chosen.is_empty() {
        reasons.push("优先选取直接改动或影响分析明确关联的测试。".into());
    }
    let mut exact = 0;
    let callers: HashSet<_> = impact["direct_dependents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let high = impact["risk"] == "high";
    let mut changed_tests: HashSet<_> = changed.iter().filter_map(Value::as_str).collect();
    let mut caller_tests = callers.clone();
    let mut caller_gaps = 0;
    let mut loose = false;
    for (path, key, direct) in &sources {
        let candidates = lookup(key);
        let hits = near(path, candidates);
        if !hits.is_empty() {
            if *direct {
                changed_tests.extend(hits.iter().copied());
            } else if callers.contains(path) {
                caller_tests.extend(hits.iter().copied());
            }
            chosen.extend(hits);
            exact += 1;
            continue;
        }
        if !direct {
            if callers.contains(path) {
                caller_gaps += 1;
            }
            continue;
        }
        if candidates.is_empty() {
            let folder = fold(directory(path).rsplit('/').next().unwrap());
            let generic = matches!(
                folder.as_str(),
                "" | "main"
                    | "app"
                    | "lib"
                    | "index"
                    | "core"
                    | "model"
                    | "api"
                    | "utils"
                    | "common"
            );
            if !generic && key.starts_with(&format!("{folder}_")) {
                let hits = near(path, lookup(&folder));
                loose |= !hits.is_empty();
                chosen.extend(hits);
            }
            gaps.push(format!("未找到同名测试，需确认已有用例是否覆盖：{path}"));
        } else {
            gaps.push(format!("同名测试分属不同目录，需核对归属：{path}"));
        }
    }
    let mut seen = HashSet::new();
    chosen.retain(|&p| seen.insert(p));
    // Prioritize the change itself, then immediate callers, before truncating.
    let priority = |p: &str| {
        if changed_tests.contains(p) {
            0
        } else if caller_tests.contains(p) {
            1
        } else {
            2
        }
    };
    chosen.sort_by_key(|p| priority(p));
    let direct_count = chosen.iter().take_while(|p| priority(p) < 2).count();
    let first_count = if high || direct_count == 0 {
        chosen.len()
    } else {
        direct_count
    }
    .min(REPORT_LIMIT);
    if caller_gaps > 0 {
        gaps.push(format!(
            "{caller_gaps} 个直接调用方缺少明确同名测试，核对跨模块断言。"
        ));
    }
    if exact > 0 {
        reasons.push(format!(
            "按文件名和所属目录匹配到 {exact} 个源文件的候选测试。"
        ));
    }
    if loose {
        reasons.push("模块级候选仅供定位，需确认具体断言。".into());
    }
    let uncertain = impact["uncertain"] == true;
    if uncertain {
        gaps.push("影响范围不确定，需核对动态依赖和跨模块行为。".into());
    }
    if changed.is_empty() && affected.is_empty() {
        gaps.push("尚无文件范围，无法定位局部测试。".into());
    }
    let uncovered = !sources.is_empty() && chosen.is_empty();
    if sources.is_empty() && chosen.is_empty() && !missing && !changed.is_empty() {
        reasons.push("仅文档变化，按需核对对应内容。".into());
    } else if uncovered {
        reasons.push("无明确相关候选，不用无关测试替代验证。".into());
    }
    let wide = sources
        .iter()
        .map(|(s, _, _)| directory(s))
        .collect::<HashSet<_>>()
        .len()
        >= 4;
    let escalate = high && (uncertain || missing || uncovered || (wide && !gaps.is_empty()));
    if required {
        reasons.push("项目或任务要求完整验收，由主代理集成后统一执行一次。".into());
    } else if escalate {
        reasons.push("高风险且存在缺口，建议集成后统一完整验收一次，另核实缺口。".into());
    } else if first_count > 0 && first_count < chosen.len() && first_count < REPORT_LIMIT {
        reasons.push(format!(
            "先验前 {first_count} 项，按失败或覆盖缺口补测间接关联项。"
        ));
    } else if !chosen.is_empty() {
        reasons.push("核对候选断言，仅复用输入未变的有效局部结果。".into());
    }
    if gaps.len() > 24 {
        let extra = gaps.len() - 24;
        gaps.truncate(24);
        gaps.push(format!("另有 {extra} 项缺口未列出。"));
    }
    json!({"tests":chosen, "first_count":first_count, "full":required || escalate,
           "reasons":reasons, "gaps":gaps})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn symbol_scope_and_direct_dependencies() {
        let g = json!({
            "nodes":[
                {"id":0,"source_file":"a.gd","label":"run"},
                {"id":1,"source_file":"b.gd","label":"start"},
                {"id":2,"source_file":"c.gd"},
                {"id":3,"source_file":"a.gd","label":"other"},
                {"id":4,"source_file":"d.gd","label":"run"},
                {"id":"0","source_file":"util.gd"}
            ],
            "links":[
                {"_src":1,"_tgt":0,"source":0,"target":1},
                {"source":2,"target":1},{"source":0,"target":2},
                {"source":4,"target":3},{"source":0,"target":"0"},
                {"source":4,"target":"0"},{"source":4,"target":0,"relation":"contains"}
            ]
        });
        let r = analyze(&g, paths(&["a.gd"]), BTreeSet::from(["run"]), 2);
        assert_eq!(r["affected"], json!(["b.gd", "c.gd"]));
        assert_eq!(r["direct_dependents"], json!(["b.gd"]));
        assert_eq!(r["dependencies"], json!(["c.gd", "util.gd"]));
        assert_eq!(r["uncertain"], false);
        let r = analyze(&g, paths(&["a.gd"]), BTreeSet::new(), 1);
        assert_eq!(r["affected"], json!(["b.gd", "d.gd"]));
        assert_eq!(r["uncertain"], true);
        let r = analyze(&g, BTreeSet::new(), BTreeSet::from(["run"]), 2);
        assert_eq!(r["changed"], json!(["a.gd", "d.gd"]));
        assert_eq!(r["uncertain"], true);
    }

    #[test]
    fn score_before_truncation() {
        let mut nodes = vec![json!({"id":0,"source_file":"foo.gd"})];
        let mut links = Vec::new();
        for i in 1..=60 {
            nodes.push(json!({"id":i,"source_file":format!("m{i:02}.gd")}));
            links.push(json!({"source":i,"target":0}));
        }
        let r = report(
            &json!({"nodes":nodes,"links":links}),
            paths(&["foo.gd"]),
            BTreeSet::new(),
            2,
            paths(&["tests/test_m60.gd"]),
            false,
            true,
        );
        assert_eq!(r["impact"]["risk"], "high");
        assert_eq!(r["omitted"]["affected"], 48);
        assert_eq!(r["omitted"]["evidence"], 42);
        assert_eq!(r["impact"]["omitted_evidence"], 12);
        assert_eq!(r["selection"]["tests"], json!(["tests/test_m60.gd"]));
        assert_eq!(r["selection"]["full"], false);
        assert_eq!(r["executed_tests"], false);
    }

    #[test]
    fn broad_impact_keeps_the_changed_sources_own_test() {
        let affected: Vec<_> = (0..20).map(|i| format!("tests/test_other{i}.gd")).collect();
        let mut available = paths(&["tests/test_trip.gd"]);
        available.extend(affected.clone());
        let impact = json!({"changed":["trip.gd"],"affected":affected});
        let result = select(&impact, &available, false);
        assert_eq!(result["tests"][0], "tests/test_trip.gd");
        assert_eq!(result["tests"].as_array().unwrap().len(), 21);
    }

    #[test]
    fn filename_matches_and_ambiguity() {
        let available = paths(&[
            "a/main_test.go",
            "b/main_test.go",
            "client_lib.spec.ts",
            "tests/test_ship.gd",
            "tests/test_boatman.gd",
        ]);
        let r = select(
            &json!({"changed":["a/main.go","clientLib.ts","boat.gd","README.md"],
                               "affected":["tests/test_ship.gd"]}),
            &available,
            false,
        );
        assert_eq!(
            r["tests"],
            json!(["a/main_test.go", "client_lib.spec.ts", "tests/test_ship.gd"])
        );
        assert_eq!(r["gaps"].as_array().unwrap().len(), 1);
        let r = select(
            &json!({"changed":["src/main.go"],"affected":[]}),
            &available,
            true,
        );
        assert_eq!(r["tests"], json!([]));
        assert_eq!(r["full"], true);
    }

    #[test]
    fn local_first_pass_deduplicates_linked_and_named_tests() {
        let impact = json!({
            "changed":["route.gd"],
            "direct_dependents":["boat.gd", "tests/test_route.gd", "unmatched.gd"],
            "affected":["tests/test_end.gd","tests/test_route.gd","boat.gd","unmatched.gd"],
            "risk":"medium"
        });
        let tests = paths(&[
            "tests/test_route.gd",
            "tests/test_boat.gd",
            "tests/test_end.gd",
        ]);
        let r = select(&impact, &tests, false);
        assert_eq!(
            r["tests"],
            json!([
                "tests/test_route.gd",
                "tests/test_boat.gd",
                "tests/test_end.gd"
            ])
        );
        assert_eq!(r["first_count"], 2);
        assert_eq!(r["gaps"].as_array().unwrap().len(), 1);
        assert_eq!(r["full"], false);
    }

    #[test]
    fn broad_but_matched_scope_stays_targeted_unless_required() {
        let impact = json!({
            "changed":["a/one.rs"],"affected":["b/two.rs","c/three.rs","d/four.rs"],
            "direct_dependents":["b/two.rs"],"risk":"high"
        });
        let tests = paths(&[
            "one_test.rs",
            "two_test.rs",
            "three_test.rs",
            "four_test.rs",
        ]);
        let r = select(&impact, &tests, false);
        assert_eq!(r["first_count"], 4);
        assert_eq!(r["full"], false);
        assert_eq!(select(&impact, &tests, true)["full"], true);
    }

    #[test]
    fn truncated_candidates_never_instruct_more_than_visible() {
        let tests: BTreeSet<_> = (0..15).map(|i| format!("tests/test_{i}.gd")).collect();
        let r = report(
            &Value::Null,
            tests.clone(),
            BTreeSet::new(),
            2,
            tests,
            false,
            true,
        );
        assert_eq!(r["selection"]["first_count"], REPORT_LIMIT);
        assert_eq!(r["omitted"]["tests"], 3);
        assert_eq!(r["status"], "partial");
        assert_eq!(r["executed_tests"], false);
    }

    #[test]
    fn fallback_and_invalid_inputs() {
        let g = json!({"engine":"rust-static","nodes":[{"id":1,"source_file":"autoload/x.gd"}]});
        let r = report(
            &g,
            paths(&["autoload/x.gd"]),
            BTreeSet::new(),
            1,
            paths(&["tests/test_x.gd"]),
            false,
            true,
        );
        assert_eq!(r["status"], "partial");
        assert_eq!(r["selection"]["full"], true);
        let cwd = std::env::current_dir().unwrap();
        for a in [
            json!({"cwd":cwd}),
            json!({"cwd":cwd,"paths":["../x"]}),
            json!({"cwd":cwd,"symbols":["  "]}),
            json!({"cwd":cwd,"paths":["a"],"depth":0}),
            json!({"cwd":cwd,"paths":["x"],"required":"false"}),
        ] {
            assert!(run(&a).is_err());
        }
    }
}
