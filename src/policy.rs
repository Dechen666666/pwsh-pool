//! Source editing boundaries. A cache hit can skip Git discovery only for reads.
use regex::Regex;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    io::{self, Read},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, LazyLock, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    },
    System::Threading::WaitForSingleObject,
};

const GIT: &str = r"C:\Program Files\Git\cmd\git.exe";
const EXT: &str = "py pyi js jsx mjs cjs ts tsx mts cts vue svelte gd gdshader gdshaderinc tscn tres md c cc cpp cxx h hh hpp cs java kt kts swift go rs rb php lua sh bash ps1 sql html htm css scss sass less dart scala r m mm zig ex exs";
const EXCLUDED: &str = "node_modules target dist build vendor __pycache__ venv coverage secrets credentials keys private";

static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(^|[._\s-])(credentials?|secrets|tokens?|passwords?|auth|id_rsa|id_ed25519|",
        r"env|keys?|apikeys?|accesskeys?|private|passwd|hooks?)([._\s-]|$)"
    ))
    .unwrap()
});
static CONFIG_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[._\s-])(secret|config|settings)([._\s-]|$)").unwrap());
static RULE_DOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(agents?|claude|gemini|skill|rules|copilot-instructions|instructions|memory)",
        r"(\..+)?\.md$"
    ))
    .unwrap()
});
static WRITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"(?i)(?:\b(?:set-content|add-content|out-file|apply_patch|writealltext|writealllines|writeallbytes|appendalltext|appendalllines)\b|\.write_(?:text|bytes)\s*\(|\bopen\s*\([^\n)]{0,512},\s*(?:mode\s*=\s*)?['"][waxr+]*[wax+]|\.writeFile(?:Sync)?\s*\(|\bsed\s+-\w*i)"#
).unwrap()
});
static SOURCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)\.(?:{})\b", EXT.replace(' ', "|"))).unwrap());
static REDIRECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
    r#"(?i)(?:^|\s)(?:>{{1,2}}|\btee(?:-object)?\s+(?:-filepath\s+)?)\s*(?:"[^"\r\n]*|'[^'\r\n]*|[^\s'";|>]+)\.(?:{})\b"#,
    EXT.replace(' ', "|")
)).unwrap()
});
static PR_BRANCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ref: refs/heads/pr/[0-9]+-[^/]+$").unwrap());

pub fn source_name(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        EXT.split_ascii_whitespace()
            .any(|e| s.eq_ignore_ascii_case(e))
    })
}

pub fn scripted_write(command: &str) -> bool {
    REDIRECT.is_match(command) || (WRITE.is_match(command) && SOURCE.is_match(command))
}

fn key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn within(path: &str, base: &str) -> bool {
    path == base || path.strip_prefix(base).is_some_and(|s| s.starts_with('/'))
}

pub fn in_scope(path: &Path) -> bool {
    let k = key(path);
    let cfg = crate::installation::get();
    cfg.roots.iter().any(|root| k != *root && within(&k, root))
        && !cfg.exclude.iter().any(|root| within(&k, root))
}

fn excluded(part: &str) -> bool {
    EXCLUDED
        .split_ascii_whitespace()
        .any(|s| part.eq_ignore_ascii_case(s))
}

pub(crate) fn reserved(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with([' ', '.'])
        || part.chars().any(|c| c < ' ' || "<>:\"/\\|?*".contains(c))
    {
        return true;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

// Permit config-like words only inside snake_case source identifiers.
// Leave directories, standalone names, environment variants and data files protected.
fn compound_source(filename: &str) -> bool {
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if ext == "tres" && stem.ends_with("_config_default") {
        return stem.strip_suffix("_config_default").is_some_and(|prefix| {
            !prefix.is_empty()
                && prefix.chars().all(char::is_alphanumeric)
                && !matches!(
                    prefix,
                    "client" | "user" | "prod" | "dev" | "local" | "api" | "app" | "db"
                )
        });
    }
    if matches!(ext, "md" | "tscn" | "tres") || !stem.contains('_') {
        return false;
    }
    let mut markers = 0;
    for word in stem.split('_') {
        match word {
            // Suffixes such as jwt_secret are credentials even in source files.
            "secret" if !stem.starts_with("secret_") && !stem.starts_with("test_secret_") => {
                return false
            }
            "secret" | "config" | "settings" => markers += 1,
            "" | "api" | "client" | "app" | "db" | "database" | "local" | "dev" | "development"
            | "prod" | "production" | "staging" | "default" | "user" | "value" => return false,
            _ if !word.chars().all(char::is_alphanumeric) => return false,
            _ => (),
        }
    }
    markers == 1
}

pub fn validate(name: &str) -> Result<(), String> {
    let extension = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    if name.chars().count() > 768
        || !EXT
            .split_ascii_whitespace()
            .any(|e| e.eq_ignore_ascii_case(extension))
    {
        return Err("expected supported source relative to Git root using /".into());
    }
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        let filename = part.to_ascii_lowercase();
        let game_identifier = parts.peek().is_none()
            && filename.strip_suffix(".gd").is_some_and(|stem| {
                stem.strip_prefix("key_")
                    .or_else(|| stem.strip_suffix("_hook"))
                    .is_some_and(|noun| {
                        !noun.is_empty()
                            && noun.chars().all(char::is_alphanumeric)
                            && !SENSITIVE.is_match(noun)
                            && !matches!(
                                noun,
                                "api"
                                    | "secret"
                                    | "public"
                                    | "access"
                                    | "jwt"
                                    | "ssh"
                                    | "signing"
                                    | "encryption"
                                    | "client"
                                    | "data"
                                    | "config"
                                    | "store"
                                    | "value"
                            )
                    })
            });
        if part.starts_with('.')
            || reserved(part)
            || excluded(part)
            || (SENSITIVE.is_match(part) && !game_identifier)
            || crate::installation::get().deny_files.contains(&filename)
        {
            return Err("excluded path".into());
        }
        if CONFIG_WORD.is_match(part)
            && (parts.peek().is_some() || !compound_source(&part.to_ascii_lowercase()))
        {
            return Err("protected configuration".into());
        }
    }
    let filename = name.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    if RULE_DOC.is_match(&filename) || filename.ends_with(".instructions.md") {
        return Err("protected tool instructions".into());
    }
    if ["vite.config", "webpack.config", "rollup.config"]
        .iter()
        .any(|p| filename.starts_with(*p))
    {
        return Err("protected configuration".into());
    }
    Ok(())
}

fn plain_dir(path: &Path) -> Result<(), String> {
    let m = fs::symlink_metadata(path).map_err(|_| "directory missing or linked")?;
    if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("directory missing or linked".into());
    }
    Ok(())
}

fn local(path: &Path) -> Result<(), String> {
    if !path.is_absolute() || !in_scope(path) || path.to_str().is_none() {
        return Err("outside permitted drive roots".into());
    }
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        match part {
            Component::Normal(s) if !reserved(&s.to_string_lossy()) => plain_dir(&current)?,
            Component::Prefix(_) | Component::RootDir => (),
            _ => return Err("noncanonical directory".into()),
        }
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| "cannot resolve directory")?;
    if crate::files::memory_protected(&canonical) {
        return Err("memory directories are read-only".into());
    }
    let real = key(&canonical);
    if real.strip_prefix("//?/").unwrap_or(&real) != key(path) {
        return Err("use canonical directory".into());
    }
    Ok(())
}

fn allowed_root(root: &Path) -> Result<(), String> {
    local(root)?;
    let k = key(root);
    for part in k.split('/').skip(2) {
        if (part.starts_with('.') && !matches!(part, ".wt" | ".worktrees")) || excluded(part) {
            return Err("excluded workspace directory".into());
        }
    }
    if crate::installation::get()
        .linked
        .iter()
        .any(|base| within(&k, base) && !k.starts_with(&format!("{base}/.wt/")))
    {
        return Err("main checkout is read-only; use an assigned PR worktree".into());
    }
    Ok(())
}

pub fn target(root: &Path, name: &str) -> Result<PathBuf, String> {
    validate(name)?;
    allowed_root(root)?;
    let mut path = root.to_path_buf();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        if parts.peek().is_some() {
            plain_dir(&path)?;
            match fs::symlink_metadata(path.join(".git")) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => return Err("nested repository requires its own root".into()),
            }
        }
    }
    if let Some(parent) = path.parent() {
        if parent != root && crate::files::memory_protected(parent) {
            return Err("memory directories are read-only".into());
        }
    }
    match fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        _ => return Err("target missing permissions, linked or not a file".into()),
    }
    Ok(path)
}

#[derive(Debug, PartialEq, Eq)]
struct Identity {
    volume: u32,
    index: u64,
    file: Option<(u64, u64, u64)>,
}

fn identity(path: &Path) -> Result<Option<Identity>, String> {
    let handle = match OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(h) => h,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot inspect workspace identity".into()),
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: handle stays open until the call returns. Read the output only on success.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle() as _, info.as_mut_ptr()) } == 0 {
        return Err("cannot verify workspace identity".into());
    }
    // SAFETY: GetFileInformationByHandle initialized all fields above.
    let info = unsafe { info.assume_init() };
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("linked Git metadata".into());
    }
    // One handle query supplies both the object ID and its file stamp.
    let pair = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    let written = info.ftLastWriteTime;
    let created = info.ftCreationTime;
    Ok(Some(Identity {
        volume: info.dwVolumeSerialNumber,
        index: pair(info.nFileIndexHigh, info.nFileIndexLow),
        file: (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0).then(|| {
            (
                pair(info.nFileSizeHigh, info.nFileSizeLow),
                pair(written.dwHighDateTime, written.dwLowDateTime),
                pair(created.dwHighDateTime, created.dwLowDateTime),
            )
        }),
    }))
}

fn small(path: &Path) -> Result<String, String> {
    let mut data = Vec::new();
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| "missing or unreadable Git marker")?;
    if f.metadata()
        .map_err(|_| "cannot inspect Git marker")?
        .file_attributes()
        & FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err("linked Git marker".into());
    }
    f.take(4097)
        .read_to_end(&mut data)
        .map_err(|_| "cannot read Git marker")?;
    if data.len() > 4096 || data.is_empty() {
        return Err("invalid Git marker".into());
    }
    String::from_utf8(data).map_err(|_| "non UTF-8 Git marker".into())
}

struct Layout {
    gitdir: PathBuf,
    common: PathBuf,
    stamp: String,
}

fn inspect(root: &Path) -> Result<Layout, String> {
    allowed_root(root)?;
    let marker = root.join(".git");
    let marker_id = identity(&marker)?.ok_or("cwd must be a Git worktree root")?;
    let (gitdir, common) = if marker_id.file.is_some() {
        let text = small(&marker)?;
        let gitdir = PathBuf::from(
            text.strip_prefix("gitdir: ")
                .ok_or("invalid worktree marker")?
                .trim(),
        );
        local(&gitdir)?;
        let parent = gitdir.parent().ok_or("invalid worktree marker")?;
        if parent.file_name().and_then(|s| s.to_str()) != Some("worktrees") {
            return Err("only normal or linked Git working trees".into());
        }
        let common = parent.parent().ok_or("invalid worktree root")?.to_owned();
        local(&common)?;
        if small(&gitdir.join("commondir"))?.trim().replace('\\', "/") != "../.." {
            return Err("unexpected Git common directory".into());
        }
        let backlink = PathBuf::from(small(&gitdir.join("gitdir"))?.trim());
        if key(&backlink) != key(&marker) {
            return Err("worktree backlink mismatch".into());
        }
        (gitdir, common)
    } else {
        (marker.clone(), marker.clone())
    };
    if common.file_name().and_then(|s| s.to_str()) != Some(".git") {
        return Err("unexpected Git metadata".into());
    }
    let parent = common.parent().ok_or("missing common root")?;
    let head = gitdir.join("HEAD");
    let revision = small(&head)?;
    for base in &crate::installation::get().linked {
        if key(parent) == *base {
            if !key(root).starts_with(&format!("{base}/.wt/"))
                || gitdir == common
                || !PR_BRANCH.is_match(revision.trim())
            {
                return Err("panel edits require a linked PR worktree".into());
            }
        } else if within(&key(root), base) {
            return Err("unexpected nested repository in panel".into());
        }
    }
    let mut ids = Vec::with_capacity(9);
    for p in [
        root.to_path_buf(),
        gitdir.clone(),
        common.clone(),
        head,
        gitdir.join("commondir"),
        gitdir.join("gitdir"),
        common.join("config"),
        gitdir.join("config.worktree"),
    ] {
        ids.push(identity(&p)?);
    }
    // HEAD alone stays unchanged when an existing branch advances. Include
    // loose branch contents or the identity of the packed refs file.
    let mut tip = None;
    if let Some(branch) = revision.trim().strip_prefix("ref: refs/heads/") {
        let mut path = common.clone();
        let mut parts = ["refs", "heads"]
            .into_iter()
            .chain(branch.split('/'))
            .peekable();
        while let Some(part) = parts.next() {
            if reserved(part) {
                return Err("invalid branch reference".into());
            }
            path.push(part);
            if identity(&path)?.is_none() {
                break;
            }
            if parts.peek().is_none() {
                tip = Some(small(&path)?);
            }
        }
        if tip.is_none() {
            ids.push(identity(&common.join("packed-refs"))?);
        }
    }
    let stamp = format!(
        "{:?}",
        (key(root), key(&gitdir), marker_id, ids, revision, tip)
    );
    Ok(Layout {
        gitdir,
        common,
        stamp,
    })
}

fn verify_git(root: &Path, layout: &Layout) -> Result<(), String> {
    let mut child = Command::new(GIT)
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "rev-parse",
            "--show-toplevel",
            "--absolute-git-dir",
            "--path-format=absolute",
            "--git-common-dir",
            "--is-inside-work-tree",
        ])
        .env_clear()
        .env(
            "SystemRoot",
            std::env::var_os("SystemRoot").ok_or("missing Windows root")?,
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
        .current_dir(root)
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "failed to start Git")?;
    let output = child.stdout.take().ok_or("missing Git output")?;
    let reader = thread::spawn(move || {
        let mut out = String::new();
        output
            .take(65537)
            .read_to_string(&mut out)
            .map_err(|_| "invalid Git output")?;
        if out.len() > 65536 {
            return Err("oversized Git output");
        }
        Ok(out)
    });
    // SAFETY: child owns the process handle throughout the bounded wait.
    let status = unsafe { WaitForSingleObject(child.as_raw_handle() as _, 4000) };
    if status != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Git root verification timed out or failed".into());
    }
    if !child.wait().is_ok_and(|exit| exit.success()) {
        return Err("unverified Git working tree".into());
    }
    let out = reader.join().map_err(|_| "Git output reader failed")??;
    let lines: Vec<_> = out.lines().collect();
    if lines.len() != 4
        || lines[3] != "true"
        || key(Path::new(lines[0])) != key(root)
        || key(Path::new(lines[1])) != key(&layout.gitdir)
        || key(Path::new(lines[2])) != key(&layout.common)
    {
        return Err("unverified Git working tree".into());
    }
    Ok(())
}

static CACHE: Mutex<VecDeque<(String, Instant)>> = Mutex::new(VecDeque::new());

// Late arrivals must not reuse a Git process that has already started.
// Each participant independently rechecks its layout and file handles.
const FULL_GROUP: usize = 10;
type Batch = Arc<OnceLock<Result<(), String>>>;

#[derive(Default)]
struct Pending {
    check: Batch,
    count: usize,
}

#[derive(Default)]
struct GitQueue {
    groups: Mutex<HashMap<String, Pending>>,
    ready: Condvar,
}

impl GitQueue {
    fn join(&self, stamp: &str) -> Result<Batch, String> {
        let mut groups = self.groups.lock().map_err(|_| "Git queue unavailable")?;
        let group = groups.entry(stamp.to_owned()).or_default();
        group.count += 1;
        if group.count == FULL_GROUP {
            // Different worktrees share this condition variable.
            self.ready.notify_all();
        }
        Ok(group.check.clone())
    }

    fn close(&self, stamp: &str) -> Result<(), String> {
        let groups = self.groups.lock().map_err(|_| "Git queue unavailable")?;
        let (mut groups, _) = self
            .ready
            .wait_timeout_while(groups, Duration::from_millis(4), |g| {
                g.get(stamp).is_some_and(|p| p.count < FULL_GROUP)
            })
            .map_err(|_| "Git queue unavailable")?;
        groups.remove(stamp).ok_or("missing Git group")?;
        Ok(())
    }
}

fn verify_group(root: &Path, layout: &Layout) -> Result<(), String> {
    static QUEUE: LazyLock<GitQueue> = LazyLock::new(GitQueue::default);
    QUEUE
        .join(&layout.stamp)?
        .get_or_init(|| {
            QUEUE.close(&layout.stamp)?;
            verify_git(root, layout)
        })
        .clone()
}

/// Only identifies the worktree for an optimistic read token. This grants no
/// write permission. Transaction commit still performs full workspace validation.
pub(crate) fn read_identity(root: &Path) -> Result<String, String> {
    Ok(inspect(root)?.stamp)
}

pub fn workspace(root: &Path, commit: bool) -> Result<String, String> {
    let layout = inspect(root)?;
    if !commit {
        let cache = CACHE
            .lock()
            .map_err(|_| "Git validation cache unavailable")?;
        if cache
            .iter()
            .any(|(s, t)| *s == layout.stamp && t.elapsed() < Duration::from_secs(15))
        {
            return Ok(layout.stamp);
        }
    }
    verify_group(root, &layout)?;
    confirm(root, &layout.stamp)?;
    let mut cache = CACHE
        .lock()
        .map_err(|_| "Git validation cache unavailable")?;
    cache.retain(|(s, _)| *s != layout.stamp);
    cache.push_back((layout.stamp.clone(), Instant::now()));
    while cache.len() > 4 {
        cache.pop_front();
    }
    Ok(layout.stamp)
}

pub fn confirm(root: &Path, stamp: &str) -> Result<(), String> {
    if inspect(root)?.stamp != stamp {
        return Err("branch or worktree changed before write".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_checks_isolate_roots_revisions_and_late_writers() {
        let q = GitQueue::default();
        let first = q.join("worktree-a@rev1").unwrap();
        for _ in 1..FULL_GROUP {
            assert!(Arc::ptr_eq(&first, &q.join("worktree-a@rev1").unwrap()));
        }
        for other in ["worktree-b@rev1", "worktree-a@rev2"] {
            assert!(!Arc::ptr_eq(&first, &q.join(other).unwrap()));
        }
        q.close("worktree-a@rev1").unwrap();
        let late = q.join("worktree-a@rev1").unwrap();
        assert!(!Arc::ptr_eq(&first, &late));
        first.set(Ok(())).unwrap();
        assert!(late.get().is_none());
    }

    #[test]
    fn partial_group_closes_and_shares_failure_only_with_its_members() {
        let q = GitQueue::default();
        let first = q.join("root").unwrap();
        let second = q.join("root").unwrap();
        q.close("root").unwrap();
        first.set(Err("Git failed".into())).unwrap();
        assert_eq!(second.get(), Some(&Err("Git failed".into())));
        assert!(q.join("root").unwrap().get().is_none());
    }

    #[test]
    fn path_boundaries() {
        for p in [
            "E:/Workspaces",
            "D:/workspaces-extra/foo",
            "E:/Workspaces/tools/any",
            "C:/Windows",
            "//server/Workspaces/project",
        ] {
            assert!(!in_scope(Path::new(p)), "{p}");
        }
        for p in [r"e:\workspaces\demo", "D:/Workspaces/demo"] {
            assert!(in_scope(Path::new(p)), "{p}");
        }
        for n in [
            "../x.py",
            "a/../x.py",
            "a//b.py",
            "c:/p.ts",
            r"tmp\x.gd",
            ".git/foo.py",
            "AUTH.py",
            "auth.json",
            "CON.py",
            "com¹.py",
            "test.js:ads",
            "a./b.js",
            "node_modules/f.ts",
            "config.dev.js",
            "vite.configx.ts",
            "foo/.claude/a.ts",
        ] {
            assert!(validate(n).is_err(), "{n}");
        }
        for n in ["main.py", "src/中文.gd", "workers/step.cpp", "math.R"] {
            assert!(validate(n).is_ok(), "{n}");
        }
    }

    #[test]
    fn ordinary_sources_and_text_assets_share_routing() {
        for name in [
            "src/settings_service.gd",
            "game/secret_voyage.gd",
            "test_secret_voyage.gd",
            "time_config_default.tres",
            "key_light.gd",
            "grappling_hook.gd",
            "time_config.gd",
            "src/settings_service.rs",
            "src/TIME_CONFIG.TS",
            "water.gdshaderinc",
            "scenes/主船.TSCN",
            "assets/mood.tres",
            "docs/变更说明.md",
        ] {
            assert!(validate(name).is_ok(), "{name}");
            assert!(source_name(Path::new(name)), "{name}");
            assert!(scripted_write(&format!("echo x > {name}")), "{name}");
        }
    }

    #[test]
    fn compound_names_do_not_relax_protected_paths_or_data() {
        for name in [
            "settings.gd",
            "secret.rs",
            "config.ts",
            "settings_local.py",
            "config_prod.js",
            "client_secret.ts",
            "jwt_secret.ts",
            "api_secret.gd",
            "key_private.gd",
            "key_secret.gd",
            "client_config_default.tres",
            "auth_settings_service.gd",
            "time_config_token.gd",
            "secret_private_key.gd",
            "secret_voyage.credentials.gd",
            "secret_voyage/config_service.gd",
            "config/settings_service.gd",
            "keys/time_config.gd",
            "settings_service.md",
            "secret_voyage.tscn",
            "time_config.tres",
            "api_keys.md",
            "server credentials.md",
            "project.godot",
            "export_presets.cfg",
            "docs/AGENTS.md",
            "agents.override.MD",
            "CLAUDE.md",
            "sub/Claude.local.md",
            "skills/foo/SKILL.md",
            "GEMINI.md",
            "copilot-instructions.md",
            "rules/backend.instructions.md",
            ".codex/notes.md",
            "../time_config.gd",
            "NUL.md",
            "x:stream.tres",
        ] {
            assert!(validate(name).is_err(), "{name}");
        }
    }

    #[test]
    fn routes() {
        for cmd in [
            r#"[IO.File]::WriteAllText("x.gd","test")"#,
            "echo 0 > f.ts",
            r#"echo 0 | Tee-Object -FilePath "a dir/f.py""#,
            "open('x.gd','w')",
        ] {
            assert!(scripted_write(cmd), "{cmd}");
        }
        for cmd in [
            "git status",
            "pwsh -File test.ps1 | Tee-Object result.log",
            "python test.py > /dev/null",
        ] {
            assert!(!scripted_write(cmd), "{cmd}");
        }
    }
}
