//! Local, caller-reported task evidence. No file bodies, commands or prompts.
use crate::acceptance;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use unicode_normalization::UnicodeNormalization;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

type Res<T> = Result<T, String>;
const OWNER: i64 = 0x41464C34;
const TTL: i64 = 7 * 86400;
const MAX_BYTES: usize = 128 * 1024;
const MAX_TASKS: i64 = 512;
const CONFLICT: &str = "Revision conflict. Get this task and reconcile before writing.";
const DB_ERROR: &str = "Task database unavailable or invalid";
const LINK_ERROR: &str = "Use a real, non-linked local directory";
const PRIVATE: &str = "Use short, non-sensitive single-line summaries";
const FILE_ERROR: &str = "Expected existing non-linked evidence";

static PRIVATE_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"prompt|command|cmdline|credentials?|password|passwd|secret|token|apikey|",
        r"authorization|privatekey|cookie|sessionid|accesskey|connectionstring|",
        r"sourcecode|fullsource|rawsource|stdout|stderr|transcript|environment|",
        r"^(?:cmd|argv|args|shell|env|code|source|content|body|messages?|input|",
        r"output|script|patch|diff|raw|auth|pwd|headers?)$|提示词|命令|密码|密钥|凭证|源码"
    ))
    .unwrap()
});

static PRIVATE_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?i)\x60{3}|-----BEGIN .*PRIVATE KEY|(?:\bbearer\s+|\bbasic\s+[a-z0-9+/]{12})|",
    r"\b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|AKIA)[a-z0-9_-]{10,}|",
    r"\beyJ[\w-]+\.[\w-]+\.[\w-]+|://[^/\s]+:[^/\s]+@|",
    r#"(?:password|passwd|pwd|api[ _-]?key|secret|token|authorization|cookie|prompt|command|命令|密码|密钥|凭证|提示词)["' ]*\s*[:=]|"#,
    r"(?:^|[;&|$\s])(?:powershell|pwsh|cmd|bash|sh|curl|wget|python[\d.]*|",
    r"node|npm|npx|pnpm|yarn|git|cargo|sudo|rm|echo|invoke-expression)(?:\.exe|\.cmd)?\s+",
    r"|(?:^|\s)(?:def|func|function)\s+\w+\s*\(|<script\b|[\p{C}\p{Zl}\p{Zp}]"
)).unwrap()
});
static TASK_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}_.-]{1,96}$").unwrap());
static OWNER_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}_./-]{1,64}$").unwrap());

fn check_text(s: &str, key: bool) -> Res<()> {
    if s.chars().count() > if key { 256 } else { 1024 } {
        return Err(PRIVATE.into());
    }
    let normalized: String = s.nfkc().collect();
    if PRIVATE_TEXT.is_match(&normalized) {
        return Err(PRIVATE.into());
    }
    if key {
        let field: String = normalized
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        if PRIVATE_FIELD.is_match(&field) {
            return Err("Sensitive ledger field".into());
        }
    }
    Ok(())
}

fn validate(value: &Value, depth: u8) -> Res<()> {
    if depth > 10 {
        return Err("Ledger state too deeply nested".into());
    }
    match value {
        Value::Object(fields) => {
            for (key, item) in fields {
                check_text(key, true)?;
                validate(item, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                validate(item, depth + 1)?;
            }
        }
        Value::String(s) => check_text(s, false)?,
        _ => (),
    }
    Ok(())
}

fn encode(state: &Value) -> Res<String> {
    let fields = state.as_object().ok_or("Invalid ledger state")?;
    if fields.keys().any(|s| {
        !matches!(
            s.as_str(),
            "requirements" | "shared_evidence" | "failures" | "assignments"
        )
    }) {
        return Err("Unknown ledger fields".into());
    }
    validate(state, 0)?;
    let raw = serde_json::to_string(state).map_err(|_| "Invalid ledger state")?;
    if raw.len() > MAX_BYTES {
        return Err("Ledger state too large".into());
    }
    Ok(raw)
}

fn check_dir(path: &Path) -> Res<()> {
    let info = fs::symlink_metadata(path).map_err(|_| LINK_ERROR)?;
    if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(LINK_ERROR.into());
    }
    Ok(())
}

fn workspace(a: &Value) -> Res<PathBuf> {
    let cwd = a["cwd"].as_str().ok_or(LINK_ERROR)?;
    let root = Path::new(cwd);
    if !root.is_absolute()
        || root.parent().is_none()
        || cwd.chars().count() > 4096
        || !matches!(root.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || cwd
            .split(['/', '\\'])
            .any(|part| part.ends_with([' ', '.']) || part.chars().any(char::is_control))
    {
        return Err(LINK_ERROR.into());
    }
    for ancestor in root.ancestors() {
        check_dir(ancestor)?;
    }
    Ok(root.components().collect())
}

fn scope(root: &Path, task_id: &str) -> [u8; 32] {
    let workspace = root.to_string_lossy().replace('/', "\\").to_lowercase();
    Sha256::digest(format!("{workspace}\0{task_id}")).into()
}

pub(crate) fn relative(name: &str) -> Res<String> {
    let name = name.replace('\\', "/");
    let normalized = name.trim_end_matches('/');
    if name.chars().count() > 360
        || normalized.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || part.ends_with(['.', ' '])
                || part
                    .chars()
                    .any(|c| c.is_control() || r#":*?"<>|[]{}"#.contains(c))
                || matches!(
                    part.to_ascii_lowercase().as_str(),
                    "auth.json" | "credentials.json" | "settings_config"
                )
                || matches!(
                    part.rsplit('.')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "key" | "pem" | "pfx"
                )
        })
    {
        return Err("Unsafe evidence path".into());
    }
    let extension = Path::new(normalized)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !"py ts tsx js jsx mjs c cpp h hpp rs gd godot gdshader tscn tres kt java md cs go css html ps1 zip exe pck apk msi aab tar gz wasm png jpg jpeg webp bmp pdf svg csv sldasm sldprt slddrw step stp"
        .split_ascii_whitespace()
        .any(|ext| ext == extension)
    {
        return Err("Expected source, scene, documentation or package path".into());
    }
    Ok(normalized.to_owned())
}

pub(crate) fn fingerprint(root: &Path, name: &str) -> Res<String> {
    stamp(root, name, true)
}

// Only explicitly declared stage inputs and outputs are content-hashed. The
// general handoff channel (paths) stays metadata-only. Never persist file data.
fn stamp(root: &Path, name: &str, strong: bool) -> Res<String> {
    let path = root.join(relative(name)?);
    if strong
        && path.components().any(|part| {
            matches!(part, Component::Normal(s) if s.to_str().is_none_or(|n| {
                crate::files::excluded(n, true) || crate::files::invalid(n)
            }))
        })
    {
        return Err(FILE_ERROR.into());
    }
    for dir in path.ancestors().skip(1).take_while(|dir| *dir != root) {
        check_dir(dir)?;
    }
    let mut options = OpenOptions::new();
    if strong {
        // FILE_SHARE_READ excludes concurrent writers and replacement while hashing.
        options.read(true).share_mode(1);
    } else {
        options.access_mode(0);
    }
    let mut handle = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .map_err(|_| FILE_ERROR)?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file remains open and the output is live for the call.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle() as _, info.as_mut_ptr()) } == 0 {
        return Err(FILE_ERROR.into());
    }
    // SAFETY: the successful query initialized the complete structure.
    let info = unsafe { info.assume_init() };
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(FILE_ERROR.into());
    }
    let pair = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
    let size = pair(info.nFileSizeHigh, info.nFileSizeLow);
    let index = pair(info.nFileIndexHigh, info.nFileIndexLow);
    let time = info.ftLastWriteTime;
    let nanos =
        (i128::from(pair(time.dwHighDateTime, time.dwLowDateTime)) - 116444736000000000) * 100;
    let metadata = format!("{size}:{nanos}:{index}");
    if !strong {
        return Ok(format!("{:x}", Sha256::digest(metadata)));
    }
    if info.nNumberOfLinks != 1 {
        return Err(FILE_ERROR.into());
    }
    let mut hash = Sha256::new();
    hash.update(metadata);
    let mut buffer = vec![0; 128 * 1024];
    let mut count = 0;
    loop {
        let n = handle.read(&mut buffer).map_err(|_| FILE_ERROR)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        count += n as u64;
    }
    if count != size {
        return Err(FILE_ERROR.into());
    }
    Ok(format!("v13:{:x}", hash.finalize()))
}

fn bindings(root: &Path, a: &Value) -> Res<Value> {
    let mut result = json!({});
    if let Some(paths) = a.get("paths") {
        for p in paths
            .as_array()
            .filter(|v| v.len() <= 16)
            .ok_or("At most 16 evidence paths")?
        {
            let name = relative(p.as_str().ok_or("Expected a relative path")?)?;
            let hash = stamp(root, &name, false)?;
            result[name] = json!(hash);
        }
    }
    Ok(result)
}

type Stamps = HashMap<(String, bool), Res<String>>;

fn changed(root: &Path, row: &Value, cache: &mut Stamps) -> bool {
    // A legacy metadata-only result must not be upgraded to a verified stage.
    if row["status"] == "passed" || row["lease"].is_string() {
        let paths = row["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .chain(
                row["artifact"]
                    .as_str()
                    .filter(|_| row["status"] == "passed"),
            );
        for p in paths {
            if !row["bindings"][p]
                .as_str()
                .is_some_and(|hash| hash.starts_with("v13:"))
            {
                return true;
            }
        }
    }
    match row.get("bindings") {
        None => false,
        Some(Value::Object(items)) => items.iter().any(|(name, hash)| {
            let strong = hash.as_str().is_some_and(|s| s.starts_with("v13:"));
            let stamp = cache
                .entry((name.clone(), strong))
                .or_insert_with(|| stamp(root, name, strong));
            !matches!(stamp, Ok(current) if hash.as_str() == Some(current.as_str()))
        }),
        Some(_) => true,
    }
}

fn refresh(root: &Path, state: &mut Value) -> Res<Vec<Value>> {
    // Deduplicate shared stage inputs within this refresh only.
    let mut stamps = Stamps::new();
    let mut stale = Vec::new();
    if let Some(rows) = state.get_mut("requirements") {
        for row in rows.as_array_mut().ok_or(DB_ERROR)? {
            if changed(root, row, &mut stamps) {
                stale.push(row["id"].clone());
                acceptance::invalidate(row);
            }
        }
    }
    if state.get("shared_evidence").is_none() {
        state["shared_evidence"] = json!([]);
    }
    state["shared_evidence"]
        .as_array_mut()
        .ok_or(DB_ERROR)?
        .retain(|item| !changed(root, item, &mut stamps));
    crate::flow::cascade(state, &mut stale);
    Ok(stale)
}

fn public_state(mut state: Value) -> Res<Value> {
    for key in ["requirements", "shared_evidence"] {
        if let Some(items) = state.get_mut(key) {
            for item in items.as_array_mut().ok_or(DB_ERROR)? {
                let fields = item.as_object_mut().ok_or(DB_ERROR)?;
                fields.remove("lease");
                fields.remove("previous");
                let paths: Vec<_> = fields
                    .remove("bindings")
                    .and_then(|v| v.as_object().map(|b| b.keys().cloned().collect()))
                    .unwrap_or_default();
                fields.insert("paths".into(), json!(paths));
            }
        }
    }
    Ok(state)
}

fn update(state: &mut Value, action: &str, a: &Value, bindings: Value) -> Res<()> {
    match action {
        "assign" => {
            let id = a["id"].as_str().ok_or("Unknown assignment")?;
            if !state["requirements"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["id"] == id))
            {
                return Err("Unknown assignment".into());
            }
            let owner = a["owner"]
                .as_str()
                .filter(|s| OWNER_LABEL.is_match(s))
                .ok_or("Expected a short owner label")?;
            if state.get("assignments").is_none() {
                state["assignments"] = json!({});
            }
            state["assignments"]
                .as_object_mut()
                .ok_or(DB_ERROR)?
                .insert(id.to_owned(), json!(owner));
        }
        "share" => {
            let evidence = a["evidence"]
                .as_str()
                .filter(|s| (1..=320).contains(&s.trim().chars().count()))
                .ok_or("Short evidence required")?;
            let item = json!({"evidence": evidence, "bindings":bindings});
            let shared = state["shared_evidence"].as_array_mut().ok_or(DB_ERROR)?;
            shared.retain(|r| r != &item);
            shared.push(item);
            if shared.len() > 12 {
                shared.drain(..shared.len() - 12);
            }
        }
        _ => acceptance::apply(state, action, a, bindings)?,
    }
    Ok(())
}

fn request(a: &Value) -> Res<(&str, &str, &str)> {
    let action = a["action"].as_str().ok_or("Missing task action")?;
    let extra: &[&str] = match action {
        "get" => &[],
        "define" => &["requirements"],
        "begin" => &["ids"],
        "record" => &["id", "status", "evidence", "paths"],
        "invalidate" => &["ids"],
        "assign" => &["id", "owner"],
        "share" => &["evidence", "paths"],
        _ => return Err("Unknown task action".into()),
    };
    if a.as_object()
        .ok_or("Invalid task request")?
        .keys()
        .any(|k| {
            !matches!(
                k.as_str(),
                "cwd" | "task_id" | "action" | "revision" | "stage"
            ) && !extra.contains(&k.as_str())
        })
    {
        return Err("Invalid task properties".into());
    }
    if action != "get" && !a["revision"].as_i64().is_some_and(|n| n >= 0) {
        return Err(CONFLICT.into());
    }
    let task = a["task_id"]
        .as_str()
        .filter(|s| TASK_ID.is_match(s))
        .ok_or("Expected project-specific task_id")?;
    let stage = match a.get("stage") {
        Some(v) => v
            .as_str()
            .filter(|s| s.chars().count() <= 40)
            .ok_or("Expected short stage")?,
        None => "",
    };
    Ok((action, task, stage))
}

pub(crate) fn open_database(path: &Path, create: bool) -> Res<Option<Connection>> {
    let parent = path.parent().ok_or(DB_ERROR)?;
    if create {
        fs::create_dir_all(parent).map_err(|_| DB_ERROR)?;
    } else if !parent.try_exists().map_err(|_| DB_ERROR)? {
        return Ok(None);
    }
    check_dir(parent)?;
    for suffix in ["", "-wal", "-journal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(name) {
            Ok(m) if m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => (),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if suffix.is_empty() && !create {
                    return Ok(None);
                }
            }
            _ => return Err(DB_ERROR.into()),
        }
    }
    let mut flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= rusqlite::OpenFlags::SQLITE_OPEN_CREATE;
    }
    Connection::open_with_flags(path, flags)
        .map(Some)
        .map_err(|_| DB_ERROR.into())
}

fn db_err(_: rusqlite::Error) -> String {
    DB_ERROR.into()
}

fn prepare(conn: &Connection) -> Res<()> {
    let owner: i64 = conn
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(db_err)?;
    if owner != OWNER {
        if owner != 0
            || conn
                .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(db_err)?
        {
            return Err("Not a ledger database".into());
        }
        conn.pragma_update(None, "application_id", OWNER)
            .map_err(db_err)?;
        conn.execute_batch(
            "CREATE TABLE tasks (
            revision INTEGER PRIMARY KEY AUTOINCREMENT,
            scope BLOB UNIQUE NOT NULL,
            expires INTEGER NOT NULL,
            state TEXT NOT NULL
        )",
        )
        .map_err(db_err)?;
    }
    Ok(())
}

fn report(action: &str, stage: &str, revision: i64, state: Value, stale: Vec<Value>) -> Res<Value> {
    let mut result = acceptance::summary(&state)?;
    if !stage.is_empty() {
        let titles = result["gaps"]
            .as_array()
            .ok_or(DB_ERROR)?
            .iter()
            .filter_map(|r| r["title"].as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(skill) = crate::skills::recommend(&titles, stage) {
            result["suggested_skill"] = json!(skill);
        }
    }
    result["ok"] = json!(true);
    result["revision"] = json!(revision);
    result["stale_ids"] = json!(stale);
    result["evidence_basis"] = json!(
        "Declared inputs/artifacts use file metadata and SHA-256. Other paths use metadata only. Invalidate on environment or undeclared dependency changes."
    );
    crate::flow::report(&state, &mut result, action);
    if action == "get" {
        result["state"] = public_state(state)?;
    }
    Ok(result)
}

fn now() -> Res<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Invalid system clock")?
        .as_secs() as i64)
}

/// Serialize the read, revision check and replacement across clients.
/// AUTOINCREMENT prevents a stale revision matching after expiry and re-creation.
fn transact(
    conn: &mut Connection,
    root: &Path,
    a: &Value,
    clock: impl FnOnce() -> Res<i64>,
) -> Res<Value> {
    let (action, task, stage) = request(a)?;
    let key = scope(root, task);
    conn.busy_timeout(Duration::from_secs(2)).map_err(db_err)?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON;")
        .map_err(db_err)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    prepare(&tx)?;
    let time = clock()?;
    tx.execute("DELETE FROM tasks WHERE expires <= ?1", [time])
        .map_err(db_err)?;
    let previous: Option<(i64, String)> = tx
        .query_row(
            "SELECT revision,state FROM tasks WHERE scope=?1",
            [key.as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    let (mut revision, mut state) = match previous {
        None => (0, json!({})),
        Some((rev, raw)) => {
            if raw.len() > MAX_BYTES {
                return Err(DB_ERROR.into());
            }
            let state = serde_json::from_str(&raw).map_err(|_| DB_ERROR)?;
            encode(&state)?;
            (rev, state)
        }
    };
    if action != "get" && a["revision"].as_i64() != Some(revision) {
        return Err(CONFLICT.into());
    }
    let mut stale = refresh(root, &mut state)?;
    if action != "get" {
        let mut bound = bindings(root, a)?;
        if action == "begin" {
            crate::flow::begin(root, &mut state, a)?;
        } else {
            if action == "record" {
                crate::flow::record(root, &state, a, &mut bound)?;
            }
            update(&mut state, action, a, bound)?;
        }
        crate::flow::cascade(&mut state, &mut stale);
        let raw = encode(&state)?;
        if revision == 0
            && tx
                .query_row("SELECT count(*) FROM tasks", [], |row| row.get::<_, i64>(0))
                .map_err(db_err)?
                >= MAX_TASKS
        {
            return Err("Ledger capacity reached".into());
        }
        tx.execute(
            "INSERT OR REPLACE INTO tasks(scope,expires,state) VALUES(?1,?2,?3)",
            params![key.as_slice(), time + TTL, raw],
        )
        .map_err(db_err)?;
        revision = tx.last_insert_rowid();
    }
    let mut result = report(action, stage, revision, state, stale)?;
    // Private tickets are consumed by run_batch and never enter the stored state.
    if action == "begin" {
        if let Some(tickets) = result["tickets"].as_array_mut() {
            for ticket in tickets {
                ticket["root"] = json!(root);
            }
        }
    }
    tx.commit().map_err(db_err)?;
    Ok(result)
}

pub fn run(a: &Value) -> Result<Value, String> {
    let (action, _, stage) = request(a)?;
    let root = workspace(a)?;
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(DB_ERROR)?;
    let path = local.join("pwsh-pool").join("tasks.sqlite3");
    if action != "get" && !path.try_exists().map_err(|_| DB_ERROR)? {
        // Reject invalid initial writes before creating even an empty database.
        if a["revision"] != 0 {
            return Err(CONFLICT.into());
        }
        let mut initial = json!({"shared_evidence":[]});
        update(&mut initial, action, a, bindings(&root, a)?)?;
        encode(&initial)?;
    }
    match open_database(&path, action != "get")? {
        Some(mut conn) => transact(&mut conn, &root, a, now),
        None => report("get", stage, 0, json!({"shared_evidence":[]}), vec![]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_at(conn: &mut Connection, a: Value, time: i64) -> Value {
        transact(conn, Path::new(env!("CARGO_MANIFEST_DIR")), &a, || Ok(time)).unwrap()
    }

    fn define() -> Value {
        json!({"task_id":"demo","action":"define","revision":0,
            "requirements":[{"id":"ui","title":"显示结果"}]})
    }

    #[test]
    fn compare_and_swap_expiry_and_scope() {
        let mut db = Connection::open_in_memory().unwrap();
        let get = json!({"task_id":"demo","action":"get"});
        let first = run_at(&mut db, define(), 10)["revision"].clone();
        assert_eq!(run_at(&mut db, get.clone(), 9 + TTL)["revision"], first);
        assert_eq!(
            run_at(&mut db, json!({"task_id":"other","action":"get"}), 9 + TTL)["revision"],
            0
        );
        assert_eq!(run_at(&mut db, get, 10 + TTL)["revision"], 0);
        let fresh = run_at(&mut db, define(), 10 + TTL)["revision"].clone();
        assert_ne!(first, fresh);
        let stale = json!({"task_id":"demo","action":"invalidate","revision":first});
        assert_eq!(
            transact(
                &mut db,
                Path::new(env!("CARGO_MANIFEST_DIR")),
                &stale,
                || Ok(11 + TTL)
            )
            .unwrap_err(),
            CONFLICT
        );
        assert_ne!(scope(Path::new("one"), "a"), scope(Path::new("two"), "a"));
        assert_eq!(
            scope(Path::new("A:/One"), "a"),
            scope(Path::new(r"a:\one"), "a")
        );
    }

    #[test]
    fn competing_clients_and_capacity() {
        let uri = format!("file:{}?mode=memory&cache=shared", uuid::Uuid::new_v4());
        let mut left = Connection::open(&uri).unwrap();
        let mut right = Connection::open(&uri).unwrap();
        let original = run_at(&mut left, define(), 10);
        let mut write = json!({"task_id":"demo","action":"assign","id":"ui","owner":"A","revision":original["revision"]});
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let saved = run_at(&mut right, write.clone(), 11);
        write["owner"] = json!("B");
        assert_eq!(
            transact(&mut left, root, &write, || Ok(12)).unwrap_err(),
            CONFLICT
        );
        left.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
            INSERT INTO tasks(scope,expires,state) SELECT i,999,'{}' FROM n",
            [MAX_TASKS - 1],
        )
        .unwrap();
        let mut other = define();
        other["task_id"] = json!("another");
        assert!(transact(&mut right, root, &other, || Ok(13))
            .unwrap_err()
            .contains("capacity"));
        write["revision"] = saved["revision"].clone();
        assert!(run_at(&mut left, write, 14)["revision"].as_i64().unwrap() > MAX_TASKS);
    }

    #[test]
    fn handoff_and_stale_bindings() {
        let mut db = Connection::open_in_memory().unwrap();
        let mut result = run_at(&mut db, define(), 1);
        for mut next in [
            json!({"action":"assign","owner":"team/a","id":"ui"}),
            json!({"action":"share","evidence":"review 1/1","paths":["src/ledger.rs"]}),
            json!({"action":"record","id":"ui","status":"passed","evidence":"review 1/1","paths":["src/ledger.rs"]}),
        ] {
            next["revision"] = result["revision"].clone();
            next["task_id"] = json!("demo");
            result = run_at(&mut db, next, 2);
        }
        let get = json!({"task_id":"demo","action":"get"});
        let current = run_at(&mut db, get.clone(), 3);
        assert_eq!(current["ready"], true);
        assert_eq!(current["state"]["assignments"]["ui"], "team/a");
        assert_eq!(
            current["state"]["shared_evidence"][0]["paths"],
            json!(["src/ledger.rs"])
        );
        assert!(!current.to_string().contains("bindings"));
        // Simulate a moved source without editing any workspace file.
        db.execute(
            "UPDATE tasks SET state=replace(state,'src/ledger.rs','missing/never-existed.rs')",
            [],
        )
        .unwrap();
        let stale = run_at(&mut db, get, 4);
        assert_eq!(stale["ready"], false);
        assert_eq!(stale["stale_ids"], json!(["ui"]));
        assert_eq!(stale["state"]["shared_evidence"], json!([]));
        assert_eq!(stale["state"]["requirements"][0]["paths"], json!([]));
    }

    #[test]
    fn privacy_limits_and_database_ownership() {
        for sample in [
            "ｐａｓｓｗｏｒｄ＝demo",
            "git status",
            "Bearer demo",
            "def demo(): pass",
            "a\nb",
            "提示词：示例",
        ] {
            assert!(encode(&json!({"shared_evidence":[sample]})).is_err());
        }
        for key in ["api-Key", "raw_source", "Prompt", "password", "command"] {
            assert!(check_text(key, true).is_err());
        }
        assert!(encode(&json!({"shared_evidence":vec!["鱼".repeat(1000);50]})).is_err());
        assert!(encode(&json!({"unknown": 1})).is_err());
        for name in [
            "../external.rs",
            "C:/outside.rs",
            r"src\..\outside.rs",
            "auth.json",
            ".secret/a.rs",
            "file.rs:foo.rs",
        ] {
            assert!(relative(name).is_err());
        }
        let mut db = Connection::open_in_memory().unwrap();
        db.execute("CREATE TABLE unrelated(x)", []).unwrap();
        assert!(transact(&mut db, Path::new("."), &define(), || Ok(1)).is_err());
        assert_eq!(
            db.query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
