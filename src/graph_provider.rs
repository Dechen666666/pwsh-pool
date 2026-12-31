//! Invoke the local, code-only Graphify CLI on a temporary, allowlisted source tree.
use super::source::{self, Entries, Result};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    env, fs,
    io::Read,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub fn executable() -> Result<PathBuf> {
    let candidates = if let Some(path) = env::var_os("PWSH_POOL_GRAPHIFY") {
        vec![PathBuf::from(path)]
    } else {
        [
            ("LOCALAPPDATA", "uv/tools/graphifyy/Scripts/graphify.exe"),
            ("USERPROFILE", ".local/bin/graphify.exe"),
        ]
        .iter()
        .filter_map(|(key, suffix)| env::var_os(key).map(|d| PathBuf::from(d).join(suffix)))
        .collect()
    };
    candidates
        .into_iter()
        .find(|p| {
            source::local(p)
                && p.is_file()
                && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"))
        })
        .ok_or_else(|| "Set PWSH_POOL_GRAPHIFY to a trusted Graphify executable".into())
}

fn command(exe: &Path, dir: &Path) -> Command {
    let mut c = Command::new(exe);
    c.creation_flags(0x08000000)
        .current_dir(dir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for k in [
        "SystemRoot",
        "WINDIR",
        "PATH",
        "PATHEXT",
        "TEMP",
        "TMP",
        "COMSPEC",
        "SYSTEMDRIVE",
        "PROGRAMFILES",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
    ] {
        if let Some(v) = env::var_os(k) {
            c.env(k, v);
        }
    }
    for k in ["HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA"] {
        c.env(k, dir);
    }
    c
}

fn wait(c: &mut Command, seconds: u64) -> Result<()> {
    let mut child = c.spawn().map_err(|_| "Graph helper not available")?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err("Graph helper failed".into()),
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("Graph helper timed out".into())
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        // This random directory was created exclusively by this invocation.
        if source::local(&self.0) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn git_filter(root: &Path, dir: &Path, files: &mut Entries) -> Result<()> {
    if !root.join(".git").exists() {
        return Ok(());
    }
    let mut c = command(Path::new(r"C:\Program Files\Git\cmd\git.exe"), dir);
    let listing = dir.join("paths.bin");
    let out = fs::File::create_new(&listing).map_err(|_| "Cannot create path list")?;
    c.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
        .arg(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .stdout(out);
    wait(&mut c, 10)?;
    drop(c);
    let bytes = bounded_read(&listing, 16 * 1024 * 1024)?;
    let names = std::str::from_utf8(&bytes).map_err(|_| "Non UTF-8 file name")?;
    let names: HashSet<_> = names.split('\0').collect();
    files.retain(|p, _| names.contains(p.as_str()));
    Ok(())
}

fn bounded_read(path: &Path, max: u64) -> Result<Vec<u8>> {
    if !source::local(path) {
        return Err("Unsafe graph file".into());
    }
    let mut data = vec![];
    fs::File::open(path)
        .and_then(|f| f.take(max + 1).read_to_end(&mut data))
        .map_err(|_| "Cannot read graph file")?;
    if data.len() as u64 > max {
        return Err("Graph file too large".into());
    }
    Ok(data)
}

pub fn published(path: &Path, signature: &str) -> Option<Value> {
    let mut graph: Value =
        serde_json::from_slice(&bounded_read(path, source::MAX_BYTES).ok()?).ok()?;
    if graph.get("signature")?.as_str()? != signature
        || !graph["nodes"].is_array()
        || !graph["links"].is_array()
    {
        return None;
    }
    graph.as_object_mut()?.remove("signature");
    Some(graph)
}

pub fn project_file(root: &Path) -> Option<(PathBuf, u64, u64, u64)> {
    use std::os::windows::fs::MetadataExt;
    let path = root.join("graphify-out/graph.json");
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file()
        || meta.len() > source::MAX_BYTES
        || !source::local(&path)
        || crate::files::memory_protected(&path)
    {
        return None;
    }
    Some((
        path,
        meta.last_write_time(),
        meta.creation_time(),
        meta.len(),
    ))
}

pub(super) fn project_only(root: &Path, cache: &Path, mut files: Entries) -> Option<Value> {
    if root.join(".git").exists() {
        let tmp = cache.join(Uuid::new_v4().to_string());
        fs::create_dir(&tmp).ok()?;
        let scratch = Scratch(tmp);
        git_filter(root, &scratch.0, &mut files).ok()?;
    }
    existing(root, &files)
}

fn existing(root: &Path, files: &Entries) -> Option<Value> {
    let (path, mtime, _, _) = project_file(root)?;
    if files.values().any(|(_, modified, _)| *modified > mtime) {
        return None;
    }
    let data = bounded_read(&path, source::MAX_BYTES).ok()?;
    let raw: Value =
        serde_json::from_slice(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data)).ok()?;
    let mut graph = filtered(&raw, files).ok()?;
    graph["origin"] = json!("project");
    // External graphs lack a verified manifest. Never claim full coverage.
    graph["partial"] = json!(true);
    Some(graph)
}

pub fn extract(root: &Path, cache: &Path, exe: Option<&Path>, mut files: Entries) -> Result<Value> {
    let tmp = cache.join(Uuid::new_v4().to_string());
    fs::create_dir(&tmp).map_err(|_| "Cannot create isolated graph input")?;
    let scratch = Scratch(tmp);
    let mirror = scratch.0.join("sources");
    fs::create_dir(&mirror).map_err(|_| "Cannot create source mirror")?;
    git_filter(root, &scratch.0, &mut files)?;
    if files.is_empty() {
        return Err("No supported source files".into());
    }
    if let Some(graph) = existing(root, &files) {
        return Ok(graph);
    }
    let exe = exe.ok_or("No fresh graph or Graphify provider. Use scoped search.")?;
    for (rel, (len, _, _)) in &files {
        let to = mirror.join(rel);
        let bytes = bounded_read(&root.join(rel), *len)?;
        if bytes.len() as u64 != *len {
            return Err("Source changed during indexing".into());
        }
        fs::create_dir_all(to.parent().unwrap())
            .and_then(|_| fs::write(to, bytes))
            .map_err(|_| "Cannot stage source")?;
    }
    let output = cache.join("provider");
    if output.exists() && !source::local(&output) {
        return Err("Unsafe provider directory".into());
    }
    let mut c = command(exe, &scratch.0);
    c.env("PYTHONUTF8", "1")
        .env("PYTHONNOUSERSITE", "1")
        .arg("extract")
        .arg(&mirror)
        .args([
            "--code-only",
            "--no-cluster",
            "--no-dedup",
            "--max-workers",
            "2",
            "--out",
        ])
        .arg(&output);
    wait(&mut c, 90)?;
    let bytes = bounded_read(&output.join("graphify-out/graph.json"), source::MAX_BYTES)?;
    let raw: Value = serde_json::from_slice(&bytes).map_err(|_| "Invalid Graphify output")?;
    filtered(&raw, &files)
}

fn filtered(raw: &Value, files: &Entries) -> Result<Value> {
    let mut nodes = Vec::new();
    let mut links = Vec::new();
    let mut ids = HashSet::new();
    let mut indexed = HashSet::new();
    for n in raw["nodes"].as_array().ok_or("Graph has no nodes")? {
        let Some(name) = n["source_file"].as_str() else {
            continue;
        };
        let path = name.replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path).to_owned();
        if !files.contains_key(&path) {
            continue;
        }
        if !n["id"].is_string() && !n["id"].is_number() {
            continue;
        }
        let Some(label) = n["label"].as_str().filter(|s| s.len() <= 512) else {
            continue;
        };
        if !ids.insert(&n["id"]) {
            return Err("Duplicate graph ID".into());
        }
        indexed.insert(path.clone());
        nodes.push(json!({"source_file":path,"source_location":n["source_location"],"id":n["id"],"label":label}));
    }
    if nodes.is_empty() {
        return Err("No indexed source symbols".into());
    }
    for e in raw["links"]
        .as_array()
        .or_else(|| raw["edges"].as_array())
        .ok_or("Graph has no edges array")?
    {
        let src = e.get("_src").unwrap_or(&e["source"]);
        let dst = e.get("_tgt").unwrap_or(&e["target"]);
        if !ids.contains(src) || !ids.contains(dst) {
            continue;
        }
        let p = e["source_file"]
            .as_str()
            .unwrap_or_default()
            .replace('\\', "/");
        links.push(json!({"source":src,"target":dst,"relation":e["relation"],"confidence":e["confidence"],
            "source_file":if files.contains_key(&p){p}else{String::new()},"source_location":e["source_location"]}));
    }
    Ok(
        json!({"engine":"graphify","root":"./","nodes":nodes,"links":links,
        "indexed_files":indexed.len(),"input_files":files.len(),"partial":indexed.len()<files.len()}),
    )
}
