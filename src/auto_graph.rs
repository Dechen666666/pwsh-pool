//! On-demand, worktree-local graph cache shared by independent MCP processes.
#[path = "graph_provider.rs"]
mod provider;
#[path = "graph_source.rs"]
mod source;

use serde_json::Value;
use sha2::{Digest, Sha256};
use source::Result;
use std::{
    env, fs,
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

struct Cached {
    dir: PathBuf,
    stamp: String,
    graph: Arc<Value>,
}
static LAST: Mutex<Option<Cached>> = Mutex::new(None);

static LAUNCH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn remember_cwd() {
    if let Ok(p) = env::current_dir() {
        let _ = LAUNCH.set(p);
    }
}

pub fn default_root() -> Result<PathBuf> {
    env::var_os("PWSH_POOL_PROJECT_ROOT")
        .map(PathBuf::from)
        .or_else(|| LAUNCH.get().cloned())
        .ok_or_else(|| "Provide a project cwd".to_owned())
}

pub fn available(cwd: &Path) -> Option<PathBuf> {
    let project = root(cwd).ok()?;
    (provider::project_file(&project).is_some() || provider::executable().is_ok())
        .then_some(project)
}

pub fn changed(cwd: &Path) {
    if let Some(root) = available(cwd) {
        let _ = thread::Builder::new()
            .name("graph-edit".into())
            .spawn(move || {
                let _ = fetch(&root, Duration::ZERO);
            });
    }
}

pub fn root(cwd: &Path) -> Result<PathBuf> {
    if matches!(
        env::var("PWSH_POOL_AUTO_GRAPH").as_deref(),
        Ok("0" | "off" | "false")
    ) {
        return Err("Automatic graphs disabled".into());
    }
    source::discover(cwd)
}

fn directory(project: &Path, create: bool) -> Result<PathBuf> {
    let base = env::var_os("PWSH_POOL_GRAPH_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("pwsh-pool/graphs-v1"))
        })
        .ok_or("Set a private local graph cache directory")?;
    let key = |p: &Path| {
        p.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase()
    };
    let workspace = key(project);
    if !base.is_absolute()
        || base.parent().is_none()
        || key(&base) == workspace
        || key(&base).starts_with(&(workspace.clone() + "/"))
        || base.ancestors().any(|p| p.join(".git").exists())
        || !base
            .ancestors()
            .find(|p| p.exists())
            .is_some_and(source::local)
    {
        return Err("Graph cache must be private and outside repositories".into());
    }
    if base
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Invalid graph cache path".into());
    }
    let dir = base.join(format!("{:x}", Sha256::digest(workspace.as_bytes())));
    if create {
        fs::create_dir_all(&dir).map_err(|_| "Cannot create graph cache")?;
    }
    if !source::local(&dir) {
        return Err("Unsafe graph cache directory".into());
    }
    Ok(dir)
}

fn lookup(dir: &Path, stamp: &str) -> Option<Arc<Value>> {
    if let Some(ref last) = *LAST.lock().ok()? {
        if last.dir == dir && last.stamp == stamp {
            return Some(last.graph.clone());
        }
    }
    let graph = Arc::new(provider::published(&dir.join("current.json"), stamp)?);
    *LAST.lock().ok()? = Some(Cached {
        dir: dir.to_owned(),
        stamp: stamp.to_owned(),
        graph: graph.clone(),
    });
    Some(graph)
}

fn inputs(project: &Path) -> Result<(String, source::Entries)> {
    let (mut stamp, files) = source::scan(project)?;
    if let Some((_, modified, created, size)) = provider::project_file(project) {
        stamp.push_str(&format!("-project-v1-{modified}-{created}-{size}"));
    }
    Ok((stamp, files))
}

/// Query only published or existing project graphs. Never start indexing on a read.
pub(crate) fn cached(project: &Path) -> Option<Arc<Value>> {
    let external = provider::project_file(project).is_some();
    let dir = directory(project, external).ok()?;
    if !external && !dir.join("current.json").is_file() {
        return None;
    }
    let (stamp, files) = inputs(project).ok()?;
    if let Some(graph) = lookup(&dir, &stamp) {
        return Some(graph);
    }
    if !external {
        return None;
    }
    let graph = Arc::new(provider::project_only(project, &dir, files)?);
    if inputs(project).ok()?.0 != stamp {
        return None;
    }
    *LAST.lock().ok()? = Some(Cached {
        dir,
        stamp,
        graph: graph.clone(),
    });
    Some(graph)
}

fn publish(
    root: &Path,
    dir: &Path,
    exe: Option<&Path>,
    stamp: &str,
    entries: source::Entries,
) -> Result<()> {
    let mut graph = provider::extract(root, dir, exe, entries)?;
    graph["signature"] = Value::String(stamp.to_owned());
    let bytes = serde_json::to_vec(&graph).map_err(|_| "Invalid graph")?;
    if bytes.len() as u64 > source::MAX_BYTES {
        return Err("Graph cache size exceeded".into());
    }
    let tmp = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut f = fs::File::create_new(&tmp).map_err(|_| "Cannot create graph candidate")?;
        f.write_all(&bytes)
            .and_then(|_| f.sync_all())
            .map_err(|_| "Cannot write graph")?;
        drop(f);
        if inputs(root)?.0 != stamp {
            return Err("Source changed during graph refresh".into());
        }
        fs::rename(&tmp, dir.join("current.json")).map_err(|_| "Cannot publish graph".into())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub fn fetch(cwd: &Path, wait: Duration) -> Result<Arc<Value>> {
    let project = root(cwd)?;
    let exe = provider::executable().ok();
    let dir = directory(&project, true)?;
    let (stamp, files) = inputs(&project)?;
    if files.is_empty() {
        return Err("No graph sources".into());
    }
    if let Some(g) = lookup(&dir, &stamp) {
        return Ok(g);
    }
    let lock = dir.join("writer.lock");
    let started = Instant::now();
    // The writer lock is released by the OS on exit. Recheck after acquiring to avoid duplicate jobs.
    match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(&lock)
    {
        Ok(lease) => {
            if let Some(g) = lookup(&dir, &stamp) {
                return Ok(g);
            }
            let (d, s) = (dir.clone(), stamp.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            thread::Builder::new()
                .name("graph-refresh".into())
                .spawn(move || {
                    let result = publish(&project, &d, exe.as_deref(), &s, files);
                    drop(lease);
                    let _ = tx.send(result);
                })
                .map_err(|_| "Cannot schedule graph refresh")?;
            if let Ok(result) = rx.recv_timeout(wait) {
                result?;
            }
        }
        Err(e) if e.raw_os_error() == Some(32) => {
            while started.elapsed() < wait {
                thread::sleep(Duration::from_millis(60));
                if fs::OpenOptions::new()
                    .write(true)
                    .share_mode(0)
                    .open(&lock)
                    .is_ok()
                {
                    break;
                }
            }
        }
        Err(_) => return Err("Cannot lock private graph cache".into()),
    }
    lookup(&dir, &stamp).ok_or_else(|| "Graph refreshing. Use scoped search for now.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn project_graph_has_a_consistent_stamp_and_rejects_outside_nodes() {
        let dir = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let project = dir.join("work");
        let graph = project.join("graphify-out/graph.json");
        let cache = dir.join("cache");
        fs::create_dir_all(graph.parent().unwrap()).unwrap();
        fs::create_dir(&cache).unwrap();
        fs::write(project.join("a.py"), "def check(): pass").unwrap();
        fs::write(&graph, r#"{"nodes":[{"id":"a","source_file":"./a.py","label":"check","source_location":"L1"},{"id":"b","source_file":"../b.py","label":"outside"}],"edges":[]}"#).unwrap();
        let (stamp, files) = inputs(&project).unwrap();
        publish(&project, &cache, None, &stamp, files).unwrap();
        let doc = provider::published(&cache.join("current.json"), &stamp).unwrap();
        assert_eq!(doc["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(doc["origin"], "project");
        assert_eq!(doc["partial"], true);
        fs::write(&graph, "invalid").unwrap();
        let (changed, files) = inputs(&project).unwrap();
        assert_ne!(stamp, changed);
        assert!(publish(&project, &cache, None, &changed, files).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn roots_and_freshness() {
        let dir = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        assert_eq!(source::discover(&src).unwrap(), dir);
        let file = src.join("demo.rs");
        fs::write(&file, "fn a() {}").unwrap();
        let (initial, files) = source::scan(&dir).unwrap();
        assert_eq!(files.len(), 1);
        fs::write(src.join("private.rs"), "").unwrap();
        assert_eq!(initial, source::scan(&dir).unwrap().0);
        fs::write(&file, "fn other() {}").unwrap();
        assert_ne!(initial, source::scan(&dir).unwrap().0);
        fs::remove_file(file).unwrap();
        assert!(source::scan(&dir).unwrap().1.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
}
