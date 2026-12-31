//! Graph-first guidance for broad, unbounded source reads. No alternate file access.
use crate::{files, graph};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn targets(name: &str, a: &Value) -> Option<Vec<String>> {
    if !matches!(name, "read_files" | "inspect_files")
        || a.as_object()?.keys().any(|k| {
            !matches!(
                k.as_str(),
                "cwd" | "files" | "focus_reason" | "agent_id" | "max_chars"
            )
        })
    {
        return None;
    }
    let reason = a["focus_reason"].as_str().unwrap_or("").trim_start();
    if let Some((tag, _)) = reason.split_once([':', '：']) {
        if matches!(
            tag.trim().to_ascii_lowercase().as_str(),
            "必要复核"
                | "独立复核"
                | "完整全文"
                | "编辑快照"
                | "终验"
                | "final"
                | "independent review"
                | "full read"
                | "edit snapshot"
        ) {
            return None;
        }
    }
    let rows = a["files"].as_array()?;
    if !(2..=32).contains(&rows.len()) {
        return None;
    }
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for item in rows {
        let path = item["path"].as_str()?.replace('\\', "/");
        let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
        if item.as_object()?.len() != 1
            || path.chars().count() > 1024
            || !graph::safe_relative(&path)
            || path
                .split('/')
                .any(|s| files::invalid(s) || files::excluded(s, false))
            || !matches!(
                ext.as_str(),
                "rs" | "py"
                    | "pyi"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "mjs"
                    | "cjs"
                    | "gd"
                    | "go"
                    | "java"
                    | "kt"
                    | "c"
                    | "cpp"
                    | "cc"
                    | "cxx"
                    | "h"
                    | "hpp"
                    | "cs"
                    | "rb"
                    | "php"
                    | "swift"
                    | "scala"
                    | "lua"
                    | "dart"
            )
            || !seen.insert(path.to_lowercase())
        {
            return None;
        }
        paths.push(path);
    }
    Some(paths)
}

fn position(node: &Value) -> Option<(usize, &str)> {
    let loc = &node["source_location"];
    let line = if let Some(n) = loc.as_u64() {
        usize::try_from(n).ok()?
    } else {
        let s = loc.as_str()?.trim().trim_start_matches('L');
        s.split(['-', ':']).next()?.parse::<usize>().ok()?
    };
    let name = node["label"]
        .as_str()?
        .trim_end_matches("()")
        .rsplit(['.', ':'])
        .next()?;
    ((1..=4_194_304).contains(&line)
        && (1..=128).contains(&name.len())
        && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
    .then_some((line, name))
}

fn excerpts(cwd: &Path, root: &Path, paths: &[String], doc: &Value) -> Option<Value> {
    let mut wanted = HashMap::new();
    for (i, path) in paths.iter().enumerate() {
        let full = cwd.join(path);
        let rel = full.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
        if !graph::safe_relative(&rel) {
            return None;
        }
        wanted.insert(rel, i);
    }
    let mut picks = vec![None; paths.len()];
    for node in doc["nodes"].as_array()? {
        let Some(source) = node["source_file"].as_str() else {
            continue;
        };
        let Some(&i) = wanted.get(&source.replace('\\', "/")) else {
            continue;
        };
        if picks[i].is_none() && node["label"].as_str() != source.rsplit(['/', '\\']).next() {
            picks[i] = position(node);
        }
    }
    let mut ranges = Vec::new();
    let mut anchors = Vec::new();
    for (path, pick) in paths.iter().zip(picks) {
        let Some((line, label)) = pick else { continue };
        ranges.push(json!({"path":path,"start":line,"end":line+3}));
        anchors.push((line, label));
        if ranges.len() == 8 {
            break;
        }
    }
    if ranges.is_empty() {
        return None;
    }
    // Dispatch without a version. Only caller-provided paths reach the normal read policy.
    let result = files::dispatch("read_files", &json!({"cwd":cwd,"files":ranges})).ok()?;
    let rows = result["files"].as_array()?;
    if result["exit_code"] != 0 || result["truncated"] != false || rows.len() != anchors.len() {
        return None;
    }
    let mut candidates = Vec::new();
    for (row, (start, label)) in rows.iter().zip(anchors) {
        let text = row["text"].as_str()?;
        let first = text.lines().next()?;
        if text.len() > 1024
            || !first
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|s| s == label)
        {
            return None;
        }
        candidates.push(
            json!({"path":row["path"],"start":start,"end":start+text.lines().count()-1,
            "label":label,"text":text}),
        );
    }
    Some(json!({
        "ok":true,"executed":true,"original_read_executed":false,"mode":"graph_guide",
        "engine":"graphify","excerpt_only":true,"exit_code":0,"stderr":"",
        "graph_scope":if doc["anchors_only"]==true {"anchors_only"} else {"current"},
        "coverage":{"requested":paths.len(),"located":candidates.len()},
        "omitted_candidates":paths.len()-candidates.len(),"candidates":candidates,
        "focus":"仅返回图谱定位并核对的片段，未执行原全文请求。缺口请指定 start/end，编辑用 edit_snapshot。必要全文或独立复核请填 必要复核:缺口 | 动作 | 完成条件，终验用 final: 前缀。"
    }))
}

pub(crate) fn route(name: &str, a: &Value) -> Option<Value> {
    let paths = targets(name, a)?;
    let raw = a["cwd"].as_str()?;
    files::local_root(raw).ok()?;
    let cwd = Path::new(raw);
    let (root, doc) = graph::guide_data(cwd)?;
    let b = excerpts(cwd, &root, &paths, &doc)?;
    if let Some(limit) = a.get("max_chars") {
        let chars: usize = b["candidates"]
            .as_array()?
            .iter()
            .filter_map(|r| r["text"].as_str())
            .map(|s| s.chars().count())
            .sum();
        if chars as u64 > limit.as_u64()? {
            return None;
        }
    }
    Some(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_only_for_broad_source_reads() {
        let mut a = json!({"files":[{"path":"src/a.rs"},{"path":"src/b.rs"}]});
        for name in ["read_files", "inspect_files"] {
            assert!(targets(name, &a).is_some());
        }
        assert!(targets("edit_snapshot", &a).is_none());
        for reason in ["必要复核:检查", "独立复核：理由", "FINAL: fresh"] {
            a["focus_reason"] = json!(reason);
            assert!(targets("read_files", &a).is_none());
        }
        a["focus_reason"] = json!("问题: 读取全文 | 已知: A | 缺口: B");
        assert!(targets("read_files", &a).is_some());
        a["files"][0]["start"] = json!(1);
        assert!(targets("read_files", &a).is_none());
        for p in [
            "../bad.rs",
            "C:/bad.rs",
            ".codex/x.rs",
            "AGENTS.md",
            "src/b.rs",
        ] {
            a["files"][0] = json!({"path":p});
            assert!(targets("read_files", &a).is_none());
        }
        a["files"][0] = json!({"path":"src/a.rs"});
        a["dirs"] = json!(["."]);
        assert!(targets("inspect_files", &a).is_none());
    }

    #[test]
    fn verify_only_requested_anchors_and_never_issue_versions() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let line = include_str!("guide.rs")
            .lines()
            .position(|s| s.starts_with("fn targets("))
            .unwrap()
            + 1;
        let paths = ["guide.rs".to_string(), "graph.rs".to_string()];
        let mut doc = json!({"nodes":[
            {"source_file":"src/not_requested.rs","label":"other","source_location":"L1"},
            {"source_file":"src/guide.rs","label":"guide.rs","source_location":"L1"},
            {"source_file":"src/guide.rs","label":"targets()","source_location":format!("L{line}")}
        ]});
        let cwd = root.join("src");
        let out = excerpts(&cwd, root, &paths, &doc).unwrap();
        assert_eq!(out["coverage"]["located"], 1);
        assert_eq!(out["candidates"][0]["path"], "guide.rs");
        assert_eq!(out["original_read_executed"], false);
        assert!(out.get("version").is_none() && out.get("files").is_none());
        doc["nodes"][2]["label"] = json!("mismatched");
        assert!(excerpts(&cwd, root, &paths, &doc).is_none());
        doc["nodes"][2]["source_location"] = json!("L0");
        assert!(excerpts(&cwd, root, &paths, &doc).is_none());
    }
}
