//! Graphify reader and read-only static fallback for the configured game tree.
use crate::symbols;
use regex::Regex;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    io::{ErrorKind, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

const SCRIPT_LIMIT: u64 = 4 * 1024 * 1024;
const GRAPH_LIMIT: u64 = 128 * 1024 * 1024;
type Stamp = (u64, u64, u64);
type Sources = BTreeMap<String, Stamp>;

fn ordinary(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn stamp(meta: &fs::Metadata) -> Stamp {
    (meta.last_write_time(), meta.creation_time(), meta.len())
}

pub(super) fn safe_relative(path: &str) -> bool {
    path.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with([' ', '.'])
            && !part.contains(['\\', ':', '\0', '*', '?', '<', '>', '|', '"'])
            && !matches!(part, "build" | "addons" | "graphify-out" | "node_modules")
    })
}

fn directory(dir: &Path) -> Result<bool, String> {
    if !dir.is_absolute() {
        return Err("expected an absolute directory".into());
    }
    let mut path = PathBuf::new();
    for part in dir.components() {
        path.push(part);
        match part {
            Component::RootDir | Component::Prefix(_) => continue,
            Component::Normal(_) => (),
            _ => return Err("noncanonical project directory".into()),
        }
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() && ordinary(&m) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            _ => return Err("linked or inaccessible project directory".into()),
        }
    }
    Ok(true)
}

pub fn game() -> Result<PathBuf, String> {
    let root = env::var_os("PWSH_POOL_PROJECT_ROOT").ok_or("set PWSH_POOL_PROJECT_ROOT")?;
    let dir = PathBuf::from(root).join("game");
    if !directory(&dir)? {
        return Err("missing game directory".into());
    }
    Ok(dir)
}

pub(super) fn scan(game: &Path, scope: Option<&str>) -> Result<Sources, String> {
    if scope.is_some_and(|s| !safe_relative(s)) {
        return Err("invalid scope".into());
    }
    let mut result = Sources::new();
    let mut stack = vec![game.join(scope.unwrap_or_default())];
    if !directory(&stack[0])? || crate::files::memory_protected(&stack[0]) {
        return Err("missing source directory".into());
    }
    let mut total = 0;
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "invalid source filename")?;
            if !safe_relative(&name) {
                continue;
            }
            let meta = entry.metadata().map_err(|e| e.to_string())?;
            if !ordinary(&meta) {
                continue;
            }
            if meta.is_dir() && scope.is_none() {
                if !crate::files::memory_protected(&entry.path()) {
                    stack.push(entry.path());
                }
            } else if meta.is_file() {
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
                if ext.as_deref() != Some("gd")
                    && (scope.is_some()
                        || !matches!(ext.as_deref(), Some("tscn" | "tres" | "godot")))
                {
                    continue;
                }
                let path = entry.path();
                let rel = path.strip_prefix(game).map_err(|_| "path outside game")?;
                total += meta.len();
                if total > 256 * 1024 * 1024 || result.len() >= 50_000 {
                    return Err("source inventory exceeds limit".into());
                }
                result.insert(rel.to_string_lossy().replace('\\', "/"), stamp(&meta));
            }
        }
    }
    Ok(result)
}

pub(super) fn scripts(game: &Path, scope: &str) -> Result<Sources, String> {
    scan(game, Some(scope))
}

fn read(path: &Path, limit: u64) -> Result<String, String> {
    if !directory(path.parent().ok_or("missing parent")?)? {
        return Err("missing parent".into());
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || !ordinary(&meta) || meta.len() > limit {
        return Err("linked, oversized or invalid input".into());
    }
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > limit {
        return Err("input grew during read".into());
    }
    Ok(text)
}

pub(super) fn read_script(path: &Path) -> Result<String, String> {
    read(path, SCRIPT_LIMIT)
}

#[derive(PartialEq)]
struct Snapshot {
    game: PathBuf,
    path: PathBuf,
    sources: Sources,
    disk: Option<Stamp>,
}

fn snapshot(game: &Path, path: &Path) -> Result<Snapshot, String> {
    let parent = path.parent().ok_or("missing graph directory")?;
    if path
        .extension()
        .is_none_or(|e| !e.eq_ignore_ascii_case("json"))
    {
        return Err("expected graph JSON path".into());
    }
    let disk = if directory(parent)? {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() && ordinary(&m) => Some(stamp(&m)),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            _ => return Err("linked or inaccessible graph".into()),
        }
    } else {
        None
    };
    Ok(Snapshot {
        game: game.into(),
        path: path.into(),
        sources: scan(game, None)?,
        disk,
    })
}

fn source(n: &Value) -> String {
    n["source_file"]
        .as_str()
        .unwrap_or_default()
        .replace('\\', "/")
}

fn current(s: &Snapshot) -> Result<Option<Value>, String> {
    let Some((time, _, _)) = s.disk else {
        return Ok(None);
    };
    if s.sources
        .values()
        .any(|&(mtime, created, _)| mtime.max(created) > time)
    {
        return Ok(None);
    }
    let raw = read(&s.path, GRAPH_LIMIT)?;
    let Ok(obj) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return Ok(None);
    };
    checked_graph(s, obj)
}

fn checked_graph(s: &Snapshot, mut obj: Value) -> Result<Option<Value>, String> {
    let Some(nodes) = obj["nodes"].as_array() else {
        return Ok(None);
    };
    if !obj["links"].is_array() {
        return Ok(None);
    }
    let covered: HashSet<_> = nodes.iter().map(source).collect();
    if s.sources
        .keys()
        .any(|p| p.to_ascii_lowercase().ends_with(".gd") && !covered.contains(p))
        || covered
            .iter()
            .any(|p| p.to_ascii_lowercase().ends_with(".gd") && !s.sources.contains_key(p))
    {
        return Ok(None);
    }
    obj["engine"] = json!("graphify");
    Ok(Some(obj))
}

fn node(nodes: &mut Vec<Value>, path: &str, label: &str, line: usize) -> usize {
    let id = nodes.len();
    nodes.push(
        json!({"id":id,"source_file":path,"label":label,"source_location":format!("L{}",line+1)}),
    );
    id
}

fn build(s: &Snapshot) -> Result<Value, String> {
    static RESOURCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"["']res://([^"'\r\n]+)["']"#).unwrap());
    let mut nodes = Vec::new();
    let mut links = Vec::new();
    let mut methods_by_line = HashMap::new();
    let mut names: HashMap<String, Vec<usize>> = HashMap::new();
    let mut files = HashMap::new();
    for path in s.sources.keys() {
        let id = node(&mut nodes, path, path.rsplit('/').next().unwrap(), 0);
        files.insert(path.as_str(), id);
    }
    // First pass collects all definitions. Reparse a file at a time to bound token memory.
    for path in s
        .sources
        .keys()
        .filter(|p| p.to_ascii_lowercase().ends_with(".gd"))
    {
        let script = symbols::parse(&read_script(&s.game.join(path))?);
        for sym in script.symbols {
            let id = node(&mut nodes, path, &sym.name, sym.start);
            if sym.kind == "Method" {
                methods_by_line.insert((files[path.as_str()], sym.start), id);
            }
            names.entry(sym.name).or_default().push(id);
            links.push(json!({"source":files[path.as_str()],"target":id,"relation":"contains"}));
            if nodes.len() > 200_000 {
                return Err("static node limit exceeded".into());
            }
        }
    }
    for (path, &(_, _, len)) in &s.sources {
        let gd = path.to_ascii_lowercase().ends_with(".gd");
        let text = read(
            &s.game.join(path),
            if gd { SCRIPT_LIMIT } else { GRAPH_LIMIT },
        )?;
        if text.len() as u64 != len {
            return Err("source changed during indexing".into());
        }
        let file = files[path.as_str()];
        let mut seen = HashSet::new();
        let mut link = |src: usize,
                        dst: usize,
                        relation: &str,
                        line: usize|
         -> Result<(), String> {
            if src != dst && seen.insert((src, dst)) {
                if links.len() >= 300_000 {
                    return Err("static link limit exceeded".into());
                }
                links.push(json!({"source":src,"target":dst,"relation":relation,
                    "confidence":"INFERRED","source_file":path,"source_location":format!("L{}",line+1)}));
            }
            Ok(())
        };
        for (line, body) in text.lines().enumerate() {
            for caps in RESOURCE.captures_iter(body.split('#').next().unwrap_or_default()) {
                if let Some(&target) = files.get(&caps[1]) {
                    link(file, target, "imports", line)?;
                }
            }
        }
        if !gd {
            continue;
        }
        let script = symbols::parse(&text);
        let mut methods = script
            .symbols
            .iter()
            .filter(|s| s.kind == "Method")
            .peekable();
        for (line, word, call) in script.uses {
            let Some(ids) = names.get(&word) else {
                continue;
            };
            if ids.len() > 8 {
                continue;
            }
            while methods.peek().is_some_and(|m| m.end < line) {
                methods.next();
            }
            let src = methods
                .peek()
                .filter(|m| m.start <= line)
                .and_then(|m| methods_by_line.get(&(file, m.start)))
                .copied()
                .unwrap_or(file);
            for &dst in ids {
                link(src, dst, if call { "calls" } else { "references" }, line)?;
            }
        }
    }
    Ok(json!({"nodes":nodes,"links":links,"engine":"rust-static"}))
}

struct Entry {
    snapshot: Snapshot,
    graph: Arc<Graph>,
}

static CACHE: Mutex<Option<Entry>> = Mutex::new(None);

fn load(game: &Path, path: &Path, refresh_check: bool) -> Result<Option<Arc<Graph>>, String> {
    let mut cache = CACHE.lock().map_err(|_| "graph cache unavailable")?;
    let state = snapshot(game, path)?;
    let mut stale = false;
    if let Some(prev) = cache.as_ref() {
        if prev.snapshot == state {
            return Ok(Some(prev.graph.clone()));
        }
        // A deleted source or a backdated edit need not advance the newest mtime.
        stale = prev.snapshot.game == state.game
            && prev.snapshot.path == state.path
            && prev.snapshot.disk == state.disk;
    }
    let disk = if stale { None } else { current(&state)? };
    let obj = match disk {
        Some(obj) => obj,
        None if refresh_check => return Ok(None),
        None => build(&state)?,
    };
    if snapshot(game, path)? != state {
        return Err("graph inputs changed; use focused search".into());
    }
    let graph = Arc::new(Graph::new(obj));
    *cache = Some(Entry {
        snapshot: state,
        graph: graph.clone(),
    });
    Ok(Some(graph))
}

fn paths() -> Result<(PathBuf, PathBuf), String> {
    let game = game()?;
    let path = env::var_os("PWSH_POOL_GRAPH_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| game.parent().unwrap().join("build/graphify-out/graph.json"));
    Ok((game, path))
}

/// For navigation only. The game graph often predates a local edit. Keep
/// anchors only, never share unverified edges with lookup or change_impact.
pub(crate) fn guide_data(cwd: &Path) -> Option<(PathBuf, Arc<Value>)> {
    if !uses_configured_game(cwd) {
        let root = crate::auto_graph::root(cwd).ok()?;
        let doc = crate::auto_graph::cached(&root)?;
        return (doc["engine"] == "graphify").then_some((root, doc));
    }
    type Anchors = (PathBuf, Stamp, Arc<Value>);
    static GUIDE: Mutex<Option<Anchors>> = Mutex::new(None);
    let (root, path) = paths().ok()?;
    if crate::files::memory_protected(&path)
        || !path.extension()?.eq_ignore_ascii_case("json")
        || !directory(path.parent()?).ok()?
    {
        return None;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !ordinary(&meta) || !meta.is_file() {
        return None;
    }
    let id = stamp(&meta);
    let mut cache = GUIDE.lock().ok()?;
    if let Some((p, s, doc)) = cache.as_ref() {
        if p == &path && *s == id {
            return Some((root, doc.clone()));
        }
    }
    let raw = read(&path, GRAPH_LIMIT).ok()?;
    let mut doc: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    doc["links"].as_array()?;
    let mut nodes = doc.get_mut("nodes")?.take();
    for node in nodes.as_array_mut()? {
        node.as_object_mut()?
            .retain(|k, _| matches!(k.as_str(), "source_file" | "source_location" | "label"));
    }
    let mut data = json!({"anchors_only":true});
    data["nodes"] = nodes;
    let doc = Arc::new(data);
    *cache = Some((path, id, doc.clone()));
    Some((root, doc))
}

fn configured(refresh_check: bool) -> Result<Option<Arc<Graph>>, String> {
    let (game, path) = paths()?;
    load(&game, &path, refresh_check)
}

fn install_at(
    game: &Path,
    path: &Path,
    mut data: Value,
    cache: &mut Option<Entry>,
) -> Result<(), String> {
    let state = snapshot(game, path)?;
    let mut ids = HashSet::new();
    let nodes = data
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .ok_or("missing Graphify nodes")?;
    for node in nodes {
        let rel = source(node);
        let rel = rel.strip_prefix("./").unwrap_or(&rel);
        if !safe_relative(rel)
            || !node["label"].is_string()
            || !(node["id"].is_string() || node["id"].is_number())
            || !ids.insert(node["id"].clone())
        {
            return Err("invalid Graphify node".into());
        }
        node["source_file"] = json!(rel);
    }
    for edge in data["links"].as_array().ok_or("missing Graphify links")? {
        if !ids.contains(edge.get("_src").unwrap_or(&edge["source"]))
            || !ids.contains(edge.get("_tgt").unwrap_or(&edge["target"]))
            || !edge["relation"].is_string()
        {
            return Err("invalid Graphify link".into());
        }
    }
    let graph = checked_graph(&state, data)?.ok_or("incomplete Graphify coverage")?;
    if state != snapshot(game, path)? {
        return Err("source changed during graph installation".into());
    }
    *cache = Some(Entry {
        snapshot: state,
        graph: Arc::new(Graph::new(graph)),
    });
    Ok(())
}

/// The caller also checks the input stamp across the external extraction.
pub fn install(data: Value) -> Result<(), String> {
    let (game, path) = paths()?;
    let mut cache = CACHE.lock().map_err(|_| "graph cache unavailable")?;
    install_at(&game, &path, data, &mut cache)
}

pub fn needs_refresh() -> Result<bool, String> {
    Ok(configured(true)?.is_none_or(|g| g.doc["engine"] != "graphify"))
}

fn active_graph() -> Result<Arc<Graph>, String> {
    configured(false)?.ok_or_else(|| "graph unavailable".into())
}

pub fn data() -> Result<Arc<Value>, String> {
    Ok(active_graph()?.doc.clone())
}

const EDGE_LIMIT: usize = 14;

struct Graph {
    doc: Arc<Value>,
    index: OnceLock<Vec<SearchNode>>,
}

struct SearchNode {
    position: usize,
    label: String,
    length: usize,
    path: String,
    // The last node with a given id supplies relationship labels, even for duplicate ids.
    canonical: usize,
    // (edge position, source position, target position) in the original document.
    edges: Vec<(usize, usize, usize)>,
}

impl Graph {
    fn new(doc: Value) -> Self {
        Self {
            doc: Arc::new(doc),
            index: OnceLock::new(),
        }
    }

    fn index(&self) -> &[SearchNode] {
        self.index.get_or_init(|| {
            let raw = self.doc["nodes"].as_array().unwrap();
            let mut by_id = HashMap::with_capacity(raw.len());
            let mut nodes = Vec::with_capacity(raw.len());
            for (position, n) in raw.iter().enumerate() {
                let (Some(id), Some(label)) = (n.get("id"), n["label"].as_str()) else {
                    continue;
                };
                if !id.is_string() && !id.is_number() {
                    continue;
                }
                by_id.insert(id, nodes.len());
                nodes.push(SearchNode {
                    position,
                    label: label.to_lowercase(),
                    length: label.chars().count(),
                    path: source(n).to_lowercase(),
                    canonical: nodes.len(),
                    edges: Vec::new(),
                });
            }
            if by_id.len() != nodes.len() {
                for n in &mut nodes {
                    n.canonical = by_id[&raw[n.position]["id"]];
                }
            }
            for (i, e) in self.doc["links"].as_array().unwrap().iter().enumerate() {
                if e["relation"] == "contains" {
                    continue;
                }
                let a = e.get("_src").unwrap_or(&e["source"]);
                let b = e.get("_tgt").unwrap_or(&e["target"]);
                let (Some(&src), Some(&dst)) = (by_id.get(a), by_id.get(b)) else {
                    continue;
                };
                let edge = (i, nodes[src].position, nodes[dst].position);
                // A later edge cannot fit in the first 14 of any union containing this node.
                if nodes[src].edges.len() < EDGE_LIMIT {
                    nodes[src].edges.push(edge);
                }
                if src != dst && nodes[dst].edges.len() < EDGE_LIMIT {
                    nodes[dst].edges.push(edge);
                }
            }
            nodes
        })
    }
}

fn search(graph: &Graph, term: &str, scope: &str, limit: usize) -> Value {
    let obj = &graph.doc;
    let index = graph.index();
    let mut hits = Vec::new();
    let prefix = format!("{scope}/");
    for (i, n) in index.iter().enumerate() {
        if !scope.is_empty() && n.path != scope && !n.path.starts_with(&prefix) {
            continue;
        }
        if n.label.contains(term) {
            let exact = n.label.strip_suffix("()").unwrap_or(&n.label) == term;
            hits.push((!exact, n.length, i));
        }
    }
    let total = hits.len();
    let exact = hits.iter().filter(|h| !h.0).count();
    // Original index breaks ties so equally ranked nodes retain document order.
    if total > limit {
        hits.select_nth_unstable(limit);
        hits.truncate(limit);
    }
    hits.sort_unstable();
    let mut nodes = Vec::new();
    let mut selected = Vec::new();
    for (_, _, i) in hits {
        let n = &obj["nodes"][index[i].position];
        selected.extend_from_slice(&index[index[i].canonical].edges);
        nodes.push(json!([
            source(n),
            n.get("source_location").cloned().unwrap_or(json!("")),
            n["label"]
        ]));
    }
    selected.sort_unstable();
    selected.dedup();
    let mut edges = Vec::new();
    for (i, src, dst) in selected.into_iter().take(EDGE_LIMIT) {
        let e = &obj["links"][i];
        edges.push(json!([
            obj["nodes"][src]["label"],
            e["relation"],
            obj["nodes"][dst]["label"],
            e["source_file"],
            e["source_location"]
        ]));
    }
    json!({"matches":total,"exact_total":exact,"nodes":nodes,"relations":edges,
        "root":"game/","engine":obj["engine"],"note":"Static candidates only. Confirm relevant lines."})
}

pub fn uses_configured_game(cwd: &Path) -> bool {
    let Ok(game) = game() else { return false };
    let Ok(actual) = cwd.canonicalize() else {
        return false;
    };
    game.canonicalize()
        .is_ok_and(|dir| actual.starts_with(&dir) || dir.parent() == Some(actual.as_path()))
}

pub fn lookup(a: &Value, internal: bool) -> Result<Value, String> {
    let query = a["query"]
        .as_str()
        .filter(|v| v.chars().count() <= 120)
        .ok_or("query required")?;
    let query = query.trim().to_lowercase();
    let term = query.strip_suffix("()").unwrap_or(&query);
    if term.trim().is_empty() {
        return Err("nonempty search term required".into());
    }
    let limit = a
        .get("limit")
        .map_or(Some(10), Value::as_u64)
        .filter(|n| (1..=100).contains(n))
        .ok_or("invalid limit")?;
    let scope = a
        .get("scope")
        .map_or(Some(""), Value::as_str)
        .ok_or("invalid scope")?
        .replace('\\', "/")
        .to_lowercase();
    let cwd = match a.get("cwd") {
        Some(v) => PathBuf::from(v.as_str().ok_or("Invalid graph cwd")?),
        None => crate::auto_graph::default_root()?,
    };
    let specific = uses_configured_game(&cwd);
    let scope = if specific {
        scope.strip_prefix("game/").unwrap_or(&scope)
    } else {
        &scope
    };
    let scope = scope.trim_matches('/');
    if !scope.is_empty() && !safe_relative(scope) {
        return Err("invalid scope".into());
    }
    if specific {
        crate::bridge::schedule();
        return Ok(search(
            active_graph()?.as_ref(),
            term,
            scope,
            limit as usize,
        ));
    }
    let wait = std::time::Duration::from_millis(if internal { 380 } else { 4000 });
    let doc = crate::auto_graph::fetch(&cwd, wait)?;
    static AUTO: Mutex<Option<Arc<Graph>>> = Mutex::new(None);
    let graph = {
        let mut slot = AUTO
            .lock()
            .map_err(|_| "Automatic graph cache unavailable")?;
        if slot.as_ref().is_none_or(|g| !Arc::ptr_eq(&g.doc, &doc)) {
            *slot = Some(Arc::new(Graph {
                doc: doc.clone(),
                index: OnceLock::new(),
            }));
        }
        slot.as_ref().unwrap().clone()
    };
    let mut result = search(&graph, term, scope, limit as usize);
    if doc["origin"] == "project" {
        result["origin"] = json!("project");
    }
    for field in ["root", "input_files", "indexed_files", "partial"] {
        result[field] = doc[field].clone();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_priority_direction_and_scope() {
        let graph = json!({"nodes":[
            {"id":1,"label":"Sails","source_file":"ui/x.gd"},
            {"id":2,"label":"Sail()","source_file":"ui/x.gd","source_location":"L5"},
            {"id":3,"label":"Sail","source_file":"ui2/y.gd"}],
            "links":[{"source":1,"target":2,"relation":"contains"},
                     {"source":1,"target":2,"_src":2,"_tgt":1,"relation":"calls"}]});
        let hits = search(&Graph::new(graph), "sail", "ui", 1);
        assert_eq!(hits["matches"], 2);
        assert_eq!(hits["exact_total"], 1);
        assert_eq!(hits["nodes"][0], json!(["ui/x.gd", "L5", "Sail()"]));
        assert_eq!(
            hits["relations"],
            json!([["Sail()", "calls", "Sails", null, null]])
        );
    }

    #[test]
    fn cached_search_preserves_ties_edge_order_and_parallel_edges() {
        let mut links = vec![
            json!({"source":2,"target":2,"relation":"self"}),
            json!({"source":1,"target":2,"relation":"calls"}),
            json!({"source":1,"target":2,"relation":"calls"}),
        ];
        for i in 0..20 {
            links.push(json!({"source":1,"target":3,"relation":"uses","source_location":i}));
        }
        let graph = Graph::new(json!({"nodes":[
            {"id":1,"label":"Run","source_file":"b.gd"},
            {"id":2,"label":"Run","source_file":"a.gd"},
            {"id":3,"label":"Run","source_file":"c.gd"}],
            "links":links}));
        let result = search(&graph, "run", "", 2);
        assert_eq!(result["matches"], 3);
        assert_eq!(result["exact_total"], 3);
        assert_eq!(
            result["nodes"],
            json!([["b.gd", "", "Run"], ["a.gd", "", "Run"]])
        );
        let edges = result["relations"].as_array().unwrap();
        assert_eq!(edges.len(), 14);
        assert_eq!(edges[0][1], "self");
        assert_eq!(edges[1][1], "calls");
        assert_eq!(edges[2][1], "calls");
        assert_eq!(edges[13][4], 10);
        assert_eq!(
            search(&graph, "run", "a.gd", 2)["relations"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn install_validates_before_replacing_memory_only() {
        let root = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let game = root.join("game");
        let path = root.join("graph.json");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("boat.gd"), "func run():\n    pass\n").unwrap();
        let mut cache = None;
        let mut data =
            json!({"nodes":[{"id":1,"label":"run","source_file":"./boat.gd"}],"links":[]});
        install_at(&game, &path, data.clone(), &mut cache).unwrap();
        let graph = cache.as_ref().unwrap().graph.clone();
        assert_eq!(graph.doc["engine"], "graphify");
        assert_eq!(graph.doc["nodes"][0]["source_file"], "boat.gd");
        data["links"] = json!([{"source":1,"target":2,"relation":"calls"}]);
        assert!(install_at(&game, &path, data, &mut cache).is_err());
        assert!(install_at(&game, &path, json!({"nodes":[],"links":[]}), &mut cache).is_err());
        assert!(Arc::ptr_eq(&graph, &cache.unwrap().graph));
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_tracks_add_change_delete_and_preserves_disk() {
        let root = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let game = root.join("game");
        let graph = root.join("graph.json");
        fs::create_dir_all(game.join("systems")).unwrap();
        let file = game.join("systems/ship.gd");
        fs::write(&file, "func sail():\n    pass\n").unwrap();
        let raw =
            r#"{"nodes":[{"id":"a","label":"sail","source_file":"systems/ship.gd"}],"links":[]}"#;
        fs::write(&graph, raw).unwrap();
        let get = || load(&game, &graph, false).unwrap().unwrap();
        let original = get();
        assert_eq!(original.doc["engine"], "graphify");
        assert!(Arc::ptr_eq(&original, &get()));
        assert!(original.index.get().is_none());
        assert_eq!(search(&original, "sail", "", 1)["matches"], 1);
        assert!(std::ptr::eq(original.index(), get().index()));
        fs::write(&file, "func dock():\n    pass\nfunc run():\n    dock()\n").unwrap();
        let updated = get();
        assert_eq!(updated.doc["engine"], "rust-static");
        assert!(updated.index.get().is_none());
        assert_eq!(search(&updated, "sail", "", 1)["matches"], 0);
        assert_eq!(search(&updated, "dock", "", 1)["relations"][0][1], "calls");
        let extra = game.join("systems/port.gd");
        fs::write(&extra, "class_name Port\n").unwrap();
        assert_eq!(search(&get(), "port", "", 1)["exact_total"], 1);
        fs::remove_file(extra).unwrap();
        assert_eq!(search(&get(), "port", "", 1)["matches"], 0);
        assert_eq!(fs::read_to_string(&graph).unwrap(), raw);
        fs::remove_dir_all(root).unwrap();
    }
}
