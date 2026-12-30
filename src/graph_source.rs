//! Discover only local code workspaces. Never pass a caller's directory to an extractor.
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

pub type Result<T> = std::result::Result<T, String>;
pub type Entries = BTreeMap<String, (u64, u64, u64)>;
pub const MAX_BYTES: u64 = 128 * 1024 * 1024;
const MARKERS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "project.godot",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "setup.py",
    "deno.json",
];
pub fn ordinary(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & 0x400 == 0
}

pub fn local(path: &Path) -> bool {
    path.is_absolute()
        && path.to_string_lossy().as_bytes().get(1) == Some(&b':')
        && !path.components().any(|c| matches!(c, Component::ParentDir))
        && path
            .ancestors()
            .all(|p| fs::symlink_metadata(p).is_ok_and(|m| ordinary(&m)))
}

pub fn discover(cwd: &Path) -> Result<PathBuf> {
    if !local(cwd) || !cwd.is_dir() || crate::files::memory_protected(cwd) {
        return Err("Expected an absolute local project directory".into());
    }
    let mut marker = None;
    for p in cwd.ancestors().take(32) {
        if p.parent().is_none() {
            break;
        }
        let git = p.join(".git");
        if fs::symlink_metadata(git).is_ok_and(|m| ordinary(&m) && (m.is_dir() || m.is_file())) {
            return Ok(p.to_owned());
        }
        if marker.is_none()
            && MARKERS.iter().any(|name| {
                fs::symlink_metadata(p.join(name)).is_ok_and(|m| m.is_file() && ordinary(&m))
            })
        {
            marker = Some(p.to_owned());
        }
    }
    marker.ok_or_else(|| "No supported project marker".into())
}

fn allowed(name: &str, dir: bool) -> bool {
    if name.starts_with('.')
        || name.ends_with([' ', '.'])
        || name.contains([':', '/', '\\'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let lower = name.to_lowercase();
    if lower.split(['.', '-', '_']).any(|v| {
        matches!(
            v,
            "credential"
                | "credentials"
                | "private"
                | "key"
                | "keys"
                | "secret"
                | "secrets"
                | "password"
                | "token"
                | "tokens"
                | "config"
                | "settings"
                | "auth"
                | "env"
                | "cookie"
                | "cookies"
                | "passwd"
        )
    }) {
        return false;
    }
    if dir {
        return !matches!(
            lower.as_str(),
            "target"
                | "build"
                | "vendor"
                | "dist"
                | "node_modules"
                | "graphify-out"
                | "coverage"
                | "addons"
                | "__pycache__"
                | "venv"
                | "out"
                | "bin"
                | "obj"
                | "generated"
                | "backups"
                | "backup"
                | "cache"
        );
    }
    !lower.ends_with(".min.js")
        && matches!(
            lower.rsplit_once('.').map(|(_, e)| e),
            Some(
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
        )
}

pub fn scan(root: &Path) -> Result<(String, Entries)> {
    let mut files = Entries::new();
    let mut count = 0;
    let mut size = 0;
    let mut stack = vec![(root.to_owned(), String::new(), 0)];
    let mut markers = BTreeMap::new();
    while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > 40 {
            return Err("Graph directory depth exceeded".into());
        }
        if crate::files::memory_protected(&dir) {
            if depth == 0 {
                return Err("Cannot index a memory directory".into());
            }
            continue;
        }
        if depth > 0 && dir.join(".git").exists() {
            continue;
        }
        for item in fs::read_dir(&dir).map_err(|_| "Cannot enumerate project")? {
            let item = item.map_err(|_| "Cannot enumerate entry")?;
            count += 1;
            if count > 50000 {
                return Err("Graph entry limit exceeded".into());
            }
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| "Invalid file name")?;
            let meta = item.metadata().map_err(|_| "Cannot inspect entry")?;
            if !ordinary(&meta) {
                continue;
            }
            let rel = format!("{prefix}{name}");
            let stamp = (meta.len(), meta.last_write_time(), meta.creation_time());
            if name == ".gitignore" || MARKERS.contains(&name.as_str()) {
                markers.insert(rel, stamp);
                continue;
            }
            if !allowed(&name, meta.is_dir()) {
                continue;
            }
            if meta.is_dir() {
                stack.push((item.path(), format!("{rel}/"), depth + 1));
            } else if meta.is_file() {
                size += meta.len();
                if meta.len() > 4 * 1024 * 1024 || size > MAX_BYTES || files.len() >= 8192 {
                    return Err("Graph source budget exceeded".into());
                }
                files.insert(rel, stamp);
            }
        }
    }
    let mut h = Sha256::new();
    for (path, (len, mtime, created)) in files.iter().chain(markers.iter()) {
        h.update(path.as_bytes());
        h.update([0]);
        for n in [len, mtime, created] {
            h.update(n.to_le_bytes());
        }
    }
    Ok((format!("{:x}", h.finalize()), files))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_code_inputs() {
        for name in [
            ".env",
            "worker.key.rs",
            "settings.py",
            "secret.js",
            "data.json",
            "x.min.js",
            "config.ts",
            ".gitignore",
            "id_rsa",
        ] {
            assert!(!allowed(name, false));
        }
        for name in [
            "target",
            ".wt",
            "node_modules",
            "graphify-out",
            "vendor",
            "private",
        ] {
            assert!(!allowed(name, true));
        }
        for name in ["main.rs", "app.tsx", "helper.py", "player.gd"] {
            assert!(allowed(name, false));
        }
    }
}
