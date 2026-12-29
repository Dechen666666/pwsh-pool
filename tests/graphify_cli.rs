//! Requires the locally installed Graphify CLI. No model credentials or paid endpoint.
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};
use uuid::Uuid;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn index(root: &Path, cache: &Path) -> Value {
    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_pwsh-pool"))
        .arg("--index")
        .arg(root)
        .env("PWSH_POOL_GRAPH_CACHE", cache)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    eprintln!("graph {value}, {:?}", start.elapsed());
    value
}
fn graphs(cache: &Path) -> Vec<PathBuf> {
    fs::read_dir(cache)
        .unwrap()
        .map(|e| e.unwrap().path().join("current.json"))
        .filter(|p| p.is_file())
        .collect()
}
fn contains(file: &Path, symbol: &str) -> bool {
    let data: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["label"] == symbol)
}
#[test]
#[ignore = "requires Graphify CLI"]
fn shared_incremental_graph() {
    let tmp = Fixture(std::env::temp_dir().join(Uuid::new_v4().to_string()));
    let cache = tmp.0.join("cache");
    let a = tmp.0.join("a");
    let b = tmp.0.join("b");
    let src = a.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(a.join("target")).unwrap();
    fs::write(
        a.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    fs::write(src.join("lib.rs"), "pub fn first() {}\n").unwrap();
    fs::write(src.join("api.rs"), "pub fn second() {}\n").unwrap();
    fs::write(src.join("secret.rs"), "pub fn not_indexed() {}").unwrap();
    fs::write(a.join("target/other.rs"), "pub fn generated() {}").unwrap();
    std::thread::scope(|scope| {
        let shared = &cache;
        let children = [&a, &src, &a].map(|p| scope.spawn(move || index(p, shared)));
        for job in children {
            assert_eq!(job.join().unwrap()["input_files"], 2);
        }
    });
    let files = graphs(&cache);
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert!(contains(file, "first()") && contains(file, "second()"));
    let published = fs::metadata(file).unwrap().modified().unwrap();
    index(&a, &cache);
    assert_eq!(published, fs::metadata(file).unwrap().modified().unwrap());
    fs::write(src.join("lib.rs"), "pub fn changed_name() {}\n").unwrap();
    index(&a, &cache);
    assert!(contains(file, "changed_name()") && !contains(file, "first()"));
    fs::remove_file(src.join("api.rs")).unwrap();
    index(&a, &cache);
    assert!(!contains(file, "second()"));
    fs::create_dir_all(&b).unwrap();
    fs::write(b.join("pyproject.toml"), "").unwrap();
    fs::write(b.join("other.py"), "def separate():\n    return True\n").unwrap();
    assert_eq!(index(&b, &cache)["indexed_files"], 1);
    assert_eq!(graphs(&cache).len(), 2);
    assert!(!contains(file, "separate()"));
}
