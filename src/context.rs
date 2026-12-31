//! Confirm graph coordinates with guarded source reads before reporting coverage.
use crate::pipeline::{failed, fields, incomplete, number, project, relative, root, size, truth};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

type Res<T> = Result<T, String>;
type Location = (String, usize);

pub fn rel(p: &str) -> Res<String> {
    if p.is_empty() || p.chars().count() > 360 {
        return Err("invalid path length".into());
    }
    let path = p.replace('\\', "/");
    let path = path.trim_end_matches('/');
    for part in path.split('/') {
        let lower = part.to_lowercase();
        if part.is_empty()
            || part.starts_with('.')
            || part.ends_with(['.', ' '])
            || part.chars().any(|c| c < ' ' || ":*?\"<>|[]{}".contains(c))
            || matches!(
                lower.as_str(),
                "auth.json" | "credentials.json" | "settings_config"
            )
            || [".key", ".pem", ".pfx"]
                .iter()
                .any(|ext| lower.ends_with(ext))
        {
            return Err("unsafe or ambiguous path".into());
        }
    }
    Ok(path.to_owned())
}

struct Request<'a> {
    cwd: &'a str,
    base: String,
    target: String,
    file: bool,
    game: Option<String>,
    query: &'a str,
    symbols: bool,
    budget: usize,
}

impl<'a> Request<'a> {
    fn parse(a: &'a Value, project: Option<&str>) -> Res<Self> {
        fields(
            a,
            &["cwd", "path", "scope", "query", "symbols", "max_chars"],
        )?;
        let cwd = a["cwd"].as_str().ok_or("absolute Windows cwd required")?;
        let base = root(cwd)?;
        if cwd.len() > 3 {
            rel(&cwd[3..])?;
        }
        let query = a["query"]
            .as_str()
            .filter(|q| {
                !q.trim().is_empty() && q.chars().count() <= 120 && !q.chars().any(char::is_control)
            })
            .ok_or("expected literal text, 1-120 characters")?
            .trim();
        let budget = number(a.get("max_chars"), 5400, 1200, 12000)?;
        let symbols = match a.get("symbols") {
            None => false,
            Some(v) => v.as_bool().ok_or("invalid symbols")?,
        };
        let at_project = project.is_some_and(|p| relative(&base, p) == Some(""));
        let norm = |key: &str| -> Res<Option<String>> {
            let Some(v) = a.get(key) else {
                return Ok(None);
            };
            let p = rel(v.as_str().ok_or("invalid path")?)?;
            let first = p.split('/').next().unwrap().to_lowercase();
            let shorthand = matches!(
                first.as_str(),
                "systems"
                    | "ui"
                    | "tests"
                    | "autoload"
                    | "resources"
                    | "scenes"
                    | "addons"
                    | "assets"
            );
            let prefix = if at_project && shorthand { "game/" } else { "" };
            Ok(Some(format!("{base}/{prefix}{p}")))
        };
        let path = norm("path")?;
        let scope = norm("scope")?;
        if let (Some(p), Some(s)) = (&path, &scope) {
            if relative(p, s).is_none() {
                return Err("file outside scope".into());
            }
        }
        let file = path.is_some();
        let target = path.or(scope).unwrap_or_else(|| {
            if at_project {
                format!("{base}/game")
            } else {
                base.clone()
            }
        });
        let game = project.map(|p| format!("{p}/game")).filter(|g| {
            (at_project || relative(&base, g).is_some()) && relative(&target, g).is_some()
        });
        if symbols && (game.is_none() || (file && !target.to_lowercase().ends_with(".gd"))) {
            return Err("overview requires a game script".into());
        }
        Ok(Self {
            cwd,
            base,
            target,
            file,
            game,
            query,
            symbols,
            budget,
        })
    }

    fn allowed(&self, label: &str) -> bool {
        let Ok(p) = rel(label) else {
            return false;
        };
        relative(&format!("{}/{p}", self.base), &self.target)
            .is_some_and(|tail| !self.file || tail.is_empty())
    }

    fn label(&self, value: &Value) -> Option<String> {
        let path = format!("{}/{}", self.game.as_ref()?, rel(value.as_str()?).ok()?);
        let name = relative(&path, &self.base)?;
        self.allowed(name).then(|| name.to_owned())
    }

    fn search_args(&self) -> Value {
        let mut args = json!({
            "cwd":self.cwd, "patterns":[self.query], "context":2, "max_hits":6, "regex":false
        });
        let mut base = self.target.as_str();
        if self.file {
            let (parent, name) = base.rsplit_once('/').unwrap();
            base = parent;
            args["globs"] = json!([name]);
        }
        if let Some(dir) = relative(base, &self.base).filter(|s| !s.is_empty()) {
            args["base"] = json!(dir);
        }
        args
    }
}

fn indent(s: &str) -> usize {
    s.chars().take_while(|c| c.is_whitespace()).fold(0, |n, c| {
        if c == '\t' {
            n + 8 - n % 8
        } else {
            n + 1
        }
    })
}

fn function_span(lines: &[&str], hit: usize, eof: bool) -> Option<(usize, bool)> {
    static HEADER: OnceLock<Regex> = OnceLock::new();
    let header = HEADER.get_or_init(|| Regex::new(r"^\s*(?:static\s+)?func\s+\w+\s*\(").unwrap());
    if !header.is_match(lines[hit]) {
        return None;
    }
    let level = indent(lines[hit]);
    let mut end = lines.len();
    let mut complete = eof;
    for (index, line) in lines.iter().enumerate().skip(hit + 1) {
        if !line.trim().is_empty() && !line.trim_start().starts_with('#') && indent(line) <= level {
            end = index;
            complete = true;
            break;
        }
    }
    while end > hit + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let body = &lines[hit..end];
    complete &= body.len() > 1
        && body
            .iter()
            .any(|line| line.split('#').next().unwrap().contains(':'))
        && !body
            .iter()
            .any(|line| line.contains("\"\"\"") || line.contains("'''"));
    Some((end, complete))
}

fn excerpt(
    loc: &Location,
    start: usize,
    lines: &[&str],
    query: &str,
    exact: bool,
    eof: bool,
) -> Option<Value> {
    let (label, line) = loc;
    let hit = line.checked_sub(start)?;
    let text = lines.get(hit)?;
    let lower = text.to_lowercase();
    let pos = lower.find(&query.to_lowercase())?;
    if exact
        && query.starts_with(|c: char| c == '_' || c.is_alphabetic())
        && query.chars().all(|c| c == '_' || c.is_alphanumeric())
    {
        let word = Regex::new(&format!(r"(?i)\b{}\b", regex::escape(query))).ok()?;
        if !word.is_match(text) {
            return None;
        }
    }
    let span = if exact && label.to_lowercase().ends_with(".gd") {
        function_span(lines, hit, eof)
    } else {
        None
    };
    let first = if span.is_some() {
        hit
    } else {
        hit.saturating_sub(2)
    };
    let (last, mut complete) = span.unwrap_or(((hit + 5).min(lines.len()), false));
    let mut numbered = Vec::new();
    for (i, line) in lines.iter().enumerate().take(last).skip(first) {
        let mut value = line.to_string();
        if line.chars().count() > 320 {
            complete = false;
            let offset = if i == hit {
                lower[..pos].chars().count().saturating_sub(80)
            } else {
                0
            };
            value = line.chars().skip(offset).take(320).collect();
        }
        numbered.push(format!("{} {value}", start + i));
    }
    Some(json!({"path":label, "line":line, "text":numbered.join("\n"), "excerpt_only":!complete}))
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn scalar(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}

fn candidates(req: &Request<'_>, graph: &Value) -> (Vec<Location>, bool) {
    let mut exact = Vec::new();
    let mut other = Vec::new();
    let q = req.query.to_lowercase();
    let q = q.strip_suffix("()").unwrap_or(&q);
    for node in array(&graph["nodes"]).iter().take(100) {
        if array(node).len() < 3 {
            continue;
        }
        let Some(label) = req.label(&node[0]) else {
            continue;
        };
        let line = scalar(&node[1]);
        let digits = line.strip_prefix('L').unwrap_or(&line);
        if digits.starts_with('0')
            || digits.len() > 7
            || !digits.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let Ok(n) = digits.parse::<usize>() else {
            continue;
        };
        let name = scalar(&node[2]).to_lowercase();
        let group = if name.strip_suffix("()").unwrap_or(&name) == q {
            &mut exact
        } else {
            &mut other
        };
        let loc = (label, n);
        if !group.contains(&loc) {
            group.push(loc);
        }
    }
    if exact.is_empty() {
        (other, false)
    } else {
        (exact, true)
    }
}

fn relations(req: &Request<'_>, graph: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    let q = req.query.to_lowercase();
    for edge in array(&graph["relations"]).iter().take(8) {
        let e = array(edge);
        if e.len() != 5
            || !e[..3]
                .iter()
                .all(|v| v.as_str().is_some_and(|s| s.chars().count() < 145))
        {
            continue;
        }
        if let Some(label) = req.label(&e[3]) {
            if [0, 2]
                .iter()
                .any(|i| e[*i].as_str().unwrap().to_lowercase().contains(&q))
            {
                rows.push(json!([
                    e[0],
                    e[1],
                    e[2],
                    label,
                    scalar(&e[4]).chars().take(16).collect::<String>()
                ]));
            }
        }
    }
    rows
}

struct Evidence {
    out: Value,
    requested: Vec<Location>,
    total: usize,
    kind: &'static str,
    partial: bool,
}

impl Evidence {
    fn new() -> Self {
        Self {
            out: json!({"ok":false, "status":"failed", "snippets":[], "relations":[], "warnings":[]}),
            requested: Vec::new(),
            total: 0,
            kind: "search",
            partial: false,
        }
    }

    fn warn(&mut self, warning: &str) {
        let warnings = self.out["warnings"].as_array_mut().unwrap();
        if !warnings.iter().any(|w| w == warning) {
            warnings.push(json!(warning));
        }
    }

    fn seen(&self, loc: &Location) -> bool {
        array(&self.out["snippets"])
            .iter()
            .any(|s| s["path"] == loc.0 && s["line"] == loc.1)
    }

    fn coverage(&mut self) {
        let missing: Vec<_> = self
            .requested
            .iter()
            .filter(|loc| !self.seen(loc))
            .collect();
        let count = self.requested.len() - missing.len();
        let left = self.total.saturating_sub(count);
        self.out["coverage_kind"] = json!(self.kind);
        self.out["coverage"] = json!({
            "total":self.total,"returned":count,"omitted":left,
            "complete":left == 0 && !self.partial && count > 0
        });
        if left > 0 {
            self.out["omitted_candidates"] = Value::Array(
                missing
                    .iter()
                    .take(3)
                    .map(|(path, line)| json!({"path":path,"line":line}))
                    .collect(),
            );
            self.warn("candidates omitted");
        }
        let ok = truth(&self.out["snippets"]);
        self.out["ok"] = json!(ok);
        if ok {
            let partial = self.partial || left > 0 || truth(&self.out["truncated"]);
            self.out["status"] = json!(if partial { "partial" } else { "ok" });
        }
        self.out["risk"] = json!(if self.partial || left > 0 || !ok {
            "high"
        } else if self.total > 1 || self.kind != "exact" {
            "medium"
        } else {
            "low"
        });
    }

    fn finish(mut self, budget: usize) -> Value {
        self.coverage();
        if size(&self.out) <= budget {
            return self.out;
        }
        self.out["truncated"] = json!(true);
        self.out.as_object_mut().unwrap().remove("symbols");
        self.out.as_object_mut().unwrap().remove("relation_note");
        self.out["relations"] = json!([]);
        self.warn("budget limited");
        while array(&self.out["snippets"]).len() > 1 && size(&self.out) > budget {
            self.out["snippets"].as_array_mut().unwrap().pop();
            self.coverage();
        }
        while truth(&self.out["omitted_candidates"]) && size(&self.out) > budget {
            self.out["omitted_candidates"].as_array_mut().unwrap().pop();
        }
        if truth(&self.out["snippets"]) {
            self.out["status"] = json!("partial");
            if size(&self.out) > budget {
                let snippet = &mut self.out["snippets"][0];
                let prefix = format!("{} ", snippet["line"]);
                let hit = snippet["text"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .find(|line| line.starts_with(&prefix))
                    .unwrap_or_default();
                snippet["text"] = json!(hit.chars().take(200).collect::<String>());
                snippet["excerpt_only"] = json!(true);
                self.out["coverage"]["complete"] = json!(false);
                self.out["risk"] = json!("high");
            }
        }
        if size(&self.out) > budget {
            return json!({
                "ok":false, "status":"failed", "error":"response exceeds max_chars", "truncated":true,
                "coverage":{"total":self.total,"returned":0,"omitted":self.total,"complete":false}
            });
        }
        self.out
    }

    fn confirm(&mut self, req: &Request<'_>, graph: &Value, call: &mut Call<'_>) -> Res<()> {
        if graph["partial"] == true {
            self.warn("graph does not cover all source files");
            self.partial = true;
        }
        let (requested, exact) = candidates(req, graph);
        if requested.is_empty() {
            return Ok(());
        }
        self.kind = if exact { "exact" } else { "graph_candidates" };
        self.requested = requested;
        let reported = &graph[if exact { "exact_total" } else { "matches" }];
        self.total = self
            .requested
            .len()
            .max(reported.as_u64().unwrap_or_default() as usize);
        let cap = if exact { 5 } else { 2 };
        let window = if exact {
            48.min(160 / cap.min(self.total))
        } else {
            5
        };
        let files: Vec<_> = self
            .requested
            .iter()
            .take(cap)
            .map(|(p, n)| json!({"path":p,"start":n.saturating_sub(2).max(1),"end":n + window - 1}))
            .collect();
        let body = call("read_files", &json!({"cwd":req.cwd,"files":files}))?;
        if failed(&body) {
            return Err("scoped read failed".into());
        }
        self.partial |= incomplete(&body);
        for file in array(&body["files"]) {
            let label = file["path"].as_str().unwrap_or("").replace('\\', "/");
            if truth(&file["error"]) || !req.allowed(&label) {
                return Err("file unavailable".into());
            }
            let start = file["start"].as_u64().ok_or("file unavailable")? as usize;
            let lines: Vec<_> = file["text"]
                .as_str()
                .ok_or("file unavailable")?
                .lines()
                .collect();
            for loc in self.requested.iter().take(cap) {
                if label != loc.0 || self.seen(loc) {
                    continue;
                }
                let eof = !truth(&file["truncated"])
                    && start.saturating_add(lines.len()) < loc.1 + window;
                if let Some(item) = excerpt(loc, start, &lines, req.query, exact, eof) {
                    self.out["snippets"].as_array_mut().unwrap().push(item);
                }
            }
        }
        if exact
            && array(&self.out["snippets"]).iter().any(|s| {
                truth(&s["excerpt_only"])
                    && s["path"].as_str().unwrap().to_lowercase().ends_with(".gd")
            })
        {
            self.partial = true;
            self.warn("bounded excerpt");
        }
        if truth(&self.out["snippets"]) {
            self.out["source"] = json!("graph_lookup");
            self.out["relations"] = Value::Array(relations(req, graph));
            if truth(&self.out["relations"]) {
                self.out["relation_note"] = json!("Static graph candidates only");
            }
        } else {
            self.warn("unconfirmed graph position");
            self.partial = true;
        }
        Ok(())
    }

    fn search(&mut self, req: &Request<'_>, call: &mut Call<'_>) -> Res<()> {
        self.out["source"] = json!("search_files");
        let body = call("search_files", &req.search_args())?;
        if failed(&body) {
            return Err("search failed".into());
        }
        self.partial |= incomplete(&body);
        for hit in array(&body["matches"]).iter().take(6) {
            let label = hit["path"].as_str().unwrap_or("").replace('\\', "/");
            if !req.allowed(&label)
                || (!req.file
                    && label
                        .split('/')
                        .any(|part| part.eq_ignore_ascii_case("graphify-out")))
            {
                continue;
            }
            let n = hit["line"].as_u64().ok_or("invalid hit")? as usize;
            let before = array(&hit["before"]);
            if n <= before.len() {
                return Err("invalid hit".into());
            }
            let lines: Vec<_> = before
                .iter()
                .chain([&hit["text"]])
                .chain(array(&hit["after"]))
                .filter_map(Value::as_str)
                .collect();
            let loc = (label, n);
            let exact = self.kind == "exact";
            let Some(item) = excerpt(&loc, n - before.len(), &lines, req.query, exact, false)
            else {
                continue;
            };
            if self.kind == "search" && !self.requested.contains(&loc) {
                self.requested.push(loc.clone());
                self.total += 1;
            }
            if array(&self.out["snippets"]).len() < 3 && !self.seen(&loc) {
                self.out["snippets"].as_array_mut().unwrap().push(item);
            }
        }
        if !truth(&self.out["snippets"]) && !self.partial && self.total == 0 {
            self.out["status"] = json!("no_match");
        }
        if self.partial {
            self.warn("search total is a lower bound");
        }
        Ok(())
    }

    fn collect(&mut self, req: &Request<'_>, deadline: Instant, call: &mut Call<'_>) -> Res<()> {
        if let Some(game) = &req.game {
            let scope = relative(&req.target, game).ok_or("invalid scope")?;
            let args = json!({"query":req.query, "scope":scope, "limit":100, "cwd":req.cwd});
            let lookup = call("graph_lookup", &args);
            match lookup {
                Ok(graph) if !failed(&graph) => {
                    if incomplete(&graph) {
                        self.warn("incomplete graph");
                        self.partial = true;
                    }
                    if graph["origin"] == "project" {
                        self.out["graph_origin"] = json!("project");
                        self.partial = true;
                    }
                    self.confirm(req, &graph, call)?;
                }
                other => {
                    let message = other
                        .map(|g| g.to_string())
                        .unwrap_or_else(|e| e)
                        .to_lowercase();
                    if ["denied", "forbidden", "unauthori", "excluded", "permission"]
                        .iter()
                        .any(|key| message.contains(key))
                    {
                        return Err("graph denied".into());
                    }
                    self.warn("graph unavailable");
                    self.partial = true;
                }
            }
        }
        if !truth(&self.out["snippets"]) {
            self.search(req, call)?;
        }
        if req.symbols && truth(&self.out["snippets"]) {
            let label = self.out["snippets"][0]["path"].as_str().unwrap();
            let path = format!("{}/{}", req.base, label);
            if !label.to_lowercase().ends_with(".gd")
                || deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(1)
            {
                return Err("overview skipped".into());
            }
            let relative_path =
                relative(&path, req.game.as_deref().unwrap()).ok_or("overview skipped")?;
            let data = call(
                "get_symbols_overview",
                &json!({"relative_path":relative_path}),
            )?;
            if failed(&data) {
                return Err("overview failed".into());
            }
            self.out["symbols"] = data;
        }
        Ok(())
    }
}

type Call<'a> = dyn FnMut(&str, &Value) -> Res<Value> + 'a;

fn pack(a: &Value, project: Option<&str>, invoke: &mut Call<'_>) -> Res<Value> {
    let mut request = Request::parse(a, project)?;
    if request.game.is_none() && !request.symbols {
        if let Some(dir) = crate::auto_graph::available(std::path::Path::new(request.cwd)) {
            request.game = Some(root(&dir.to_string_lossy())?);
        }
    }
    let mut evidence = Evidence::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut call = |tool: &str, args: &Value| {
        if Instant::now() >= deadline {
            return Err("TimeoutError".into());
        }
        invoke(tool, args).map_err(|e| {
            if matches!(tool, "graph_lookup" | "get_symbols_overview") {
                e
            } else {
                "RuntimeError".into()
            }
        })
    };
    if let Err(warning) = evidence.collect(&request, deadline, &mut call) {
        evidence.warn(&warning);
        evidence.partial = true;
    }
    if evidence.partial {
        evidence.warn("incomplete evidence");
    }
    Ok(evidence.finish(request.budget))
}

pub fn run(a: &Value) -> Res<Value> {
    let configured = project().filter(|_| crate::graph::game().is_ok());
    let mut request = a.clone();
    let id = request.as_object_mut().and_then(|m| m.remove("agent_id"));
    pack(&request, configured.as_deref(), &mut |name, args| {
        if let Some(reader) = &id {
            if matches!(name, "read_files" | "search_files" | "inspect_files") {
                let mut bound = args.clone();
                bound["agent_id"] = reader.clone();
                return crate::runtime::inner(name, &bound);
            }
        }
        crate::runtime::inner(name, args)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize, lines: usize, extra: usize, budget: usize) -> Value {
        let args = json!({"cwd":"C:/demo","query":"reset","max_chars":budget});
        let out = pack(&args, Some("C:/demo"), &mut |tool, a| match tool {
            "graph_lookup" => {
                let mut nodes = vec![json!(["systems/a.gd", "L1", "reset_all"])];
                for i in 0..n {
                    nodes.push(json!([
                        format!("systems/f{}.gd", i / 2),
                        1 + 100 * (i % 2),
                        "reset()"
                    ]));
                }
                Ok(json!({"nodes":nodes,"exact_total":n + extra}))
            }
            "read_files" => {
                assert!(array(&a["files"]).len() <= 5);
                let mut files = Vec::new();
                for file in array(&a["files"]) {
                    let start = file["start"].as_u64().unwrap() as usize;
                    let end = file["end"].as_u64().unwrap() as usize;
                    let text: Vec<_> = (start..=end)
                        .map(|i| match (i - 1) % 100 {
                            0 => "func reset():",
                            x if x <= lines => "    pass",
                            _ => "func next():",
                        })
                        .collect();
                    files.push(json!({"path":file["path"],"start":start,"text":text.join("\n")}));
                }
                Ok(json!({"files":files}))
            }
            _ => panic!("unexpected fallback"),
        })
        .unwrap();
        assert!(size(&out) <= budget);
        out
    }

    #[test]
    fn exact_coverage_tracks_windows_and_budget() {
        let out = sample(3, 3, 0, 5400);
        assert_eq!(
            out["coverage"],
            json!({"total":3,"returned":3,"omitted":0,"complete":true})
        );
        assert!(!out["snippets"].to_string().contains("next()"));
        let out = sample(9, 3, 110, 5400);
        assert_eq!(out["coverage"]["total"], 119);
        assert_eq!(out["coverage"]["omitted"], 114);
        assert_eq!(array(&out["omitted_candidates"]).len(), 3);
        let out = sample(1, 98, 0, 5400);
        assert_eq!(out["snippets"][0]["excerpt_only"], true);
        assert_eq!(out["status"], "partial");
        let out = sample(5, 12, 0, 1200);
        assert_eq!(out["coverage"]["returned"], array(&out["snippets"]).len());
        assert_ne!(out["coverage"]["omitted"], 0);
    }

    #[test]
    fn scoped_fallback_and_symbols() {
        let args = json!({"cwd":"C:/demo","scope":"systems","query":"start","symbols":true});
        let out = pack(&args, Some("C:/demo"), &mut |tool, a| match tool {
            "graph_lookup" => Err("offline".into()),
            "search_files" => {
                assert_eq!(a["base"], "game/systems");
                Ok(json!({"matches":[
                    {"path":"game/systems2/b.gd","line":1,"text":"start"},
                    {"path":"game/systems/a.gd","line":3,"text":"func start():"}
                ]}))
            }
            "get_symbols_overview" => {
                assert_eq!(a["relative_path"], "systems/a.gd");
                Ok(json!({"Method":["start"]}))
            }
            _ => panic!(),
        })
        .unwrap();
        assert_eq!(out["coverage"]["returned"], 1);
        assert_eq!(out["status"], "partial");
        assert_eq!(out["symbols"]["Method"][0], "start");
    }

    #[test]
    fn stale_exact_position_rejects_substrings_and_partial_graphs_stay_partial() {
        let args = json!({"cwd":"C:/demo","query":"reset"});
        for stale in [true, false] {
            let line = if stale {
                "func reset_all():"
            } else {
                "func reset():"
            };
            let out = pack(&args, Some("C:/demo"), &mut |tool, _| match tool {
                "graph_lookup" => Ok(json!({
                    "nodes":[["a.gd", "L1", "reset"]],"truncated":!stale
                })),
                "read_files" => Ok(json!({
                    "files":[{"path":"game/a.gd","start":1,"text":format!("{line}\n    pass")}]
                })),
                "search_files" if stale => Ok(json!({
                    "matches":[{"path":"game/a.gd","line":1,"text":line}]
                })),
                _ => panic!(),
            })
            .unwrap();
            assert_eq!(out["coverage"]["complete"], false);
            assert_eq!(out["coverage"]["returned"], usize::from(!stale));
            assert_eq!(out["status"], if stale { "failed" } else { "partial" });
        }
    }

    #[test]
    fn access_denied_never_falls_back() {
        let mut args = json!({"cwd":"C:/demo","query":"start"});
        let out = pack(&args, Some("C:/demo"), &mut |tool, _| {
            assert_eq!(tool, "graph_lookup");
            Err("permission denied".into())
        })
        .unwrap();
        assert_eq!(out["status"], "failed");
        for path in ["../bad", "assets/.env", "C:/bad", "x:bad", "test/auth.json"] {
            args["path"] = json!(path);
            assert!(pack(&args, Some("C:/demo"), &mut |_, _| panic!()).is_err());
        }
    }
}
