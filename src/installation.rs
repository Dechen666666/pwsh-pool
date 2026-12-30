//! Installation policy is never discovered from the repository being edited.
use serde_json::Value;
use std::{
    env, fs,
    io::{self, Read},
    path::Path,
    sync::OnceLock,
};
pub struct Settings {
    pub roots: Vec<String>,
    pub exclude: Vec<String>,
    pub linked: Vec<String>,
    pub deny_files: Vec<String>,
    pub memory_roots: Vec<String>,
    pub heavy: usize,
    pub light: usize,
    pub interactive: usize,
    pub local: usize,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            roots: vec!["e:/workspaces".into(), "d:/workspaces".into()],
            exclude: vec!["e:/workspaces/tools".into()],
            linked: vec!["e:/workspaces/panel".into()],
            deny_files: vec![],
            memory_roots: vec![],
            heavy: 2,
            light: 4,
            interactive: 4,
            local: 2,
        }
    }
}
static SETTINGS: OnceLock<Settings> = OnceLock::new();
pub fn get() -> &'static Settings {
    SETTINGS.get_or_init(Settings::default)
}
fn path_key(path: &str) -> Result<String, String> {
    let key = path.replace('\\', "/").to_lowercase();
    let bytes = key.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic)
        || bytes.get(1..3) != Some(b":/")
        || key[3..].split('/').any(crate::policy::reserved)
    {
        return Err("Expected an absolute local path below a drive root".into());
    }
    Ok(key)
}
fn parse(bytes: &[u8]) -> Result<Settings, String> {
    let v: Value = serde_json::from_slice(bytes.strip_prefix(&[239, 187, 191]).unwrap_or(bytes))
        .map_err(|_| "Invalid policy JSON")?;
    crate::pipeline::fields(
        &v,
        &[
            "roots",
            "exclude",
            "linked_worktrees",
            "deny_files",
            "memory_roots",
            "heavy",
            "light",
            "interactive",
            "local",
        ],
    )?;
    let list = |key: &str| -> Result<Vec<String>, String> {
        let Some(value) = v.get(key) else {
            return Ok(vec![]);
        };
        value
            .as_array()
            .filter(|l| l.len() <= 128)
            .ok_or("Expected policy list")?
            .iter()
            .map(|s| {
                let s = s.as_str().ok_or("Expected policy string")?;
                if key == "deny_files" {
                    if crate::policy::reserved(s) {
                        return Err("Invalid policy filename".into());
                    }
                    Ok(s.to_lowercase())
                } else {
                    path_key(s)
                }
            })
            .collect()
    };
    let memory_roots = list("memory_roots")?;
    for base in &memory_roots {
        if !matches!(base.rsplit('/').next(), Some("memory" | "memories"))
            || base[3..].split('/').any(|part| {
                !matches!(part, ".claude" | ".codex")
                    && (part.starts_with('.') || crate::files::excluded(part, true))
            })
        {
            return Err("Expected a dedicated memory or memories directory".into());
        }
    }
    let roots = list("roots")?;
    if roots.is_empty() {
        return Err("At least one explicit root is required".into());
    }
    let number = |key: &str, default| crate::pipeline::number(v.get(key), default, 1, 16);
    Ok(Settings {
        roots,
        exclude: list("exclude")?,
        linked: list("linked_worktrees")?,
        deny_files: list("deny_files")?,
        memory_roots,
        heavy: number("heavy", 2)?,
        light: number("light", 4)?,
        interactive: number("interactive", 4)?,
        local: number("local", 2)?,
    })
}
pub fn load() -> io::Result<()> {
    let Some(name) = env::var_os("PWSH_POOL_POLICY_FILE") else {
        return Ok(());
    };
    let path = Path::new(&name);
    path_key(path.to_str().unwrap_or("")).map_err(io::Error::other)?;
    if path.extension().and_then(|s| s.to_str()) != Some("json")
        || path.ancestors().any(|p| p.join(".git").exists())
    {
        return Err(io::Error::other(
            "Policy must be a trusted JSON file outside Git worktrees",
        ));
    }
    let mut data = Vec::new();
    fs::File::open(path)?.take(65537).read_to_end(&mut data)?;
    if data.len() > 65536 {
        return Err(io::Error::other("Policy too large"));
    }
    SETTINGS
        .set(parse(&data).map_err(io::Error::other)?)
        .map_err(|_| io::Error::other("Policy already initialized"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trust_boundaries() {
        for s in [
            r#"{}"#,
            r#"{"roots":["C:/"]}"#,
            r#"{"roots":["E:/a/../b"]}"#,
            r#"{"roots":["E:/a"],"light":0}"#,
            r#"{"roots":["D:/a"],"typo":1}"#,
        ] {
            assert!(parse(s.as_bytes()).is_err(), "{s}");
        }
        let s = parse(br#"{"roots":["D:/Example"],"exclude":["D:/Example/private"],"light":5}"#)
            .unwrap();
        assert_eq!(s.roots, ["d:/example"]);
        assert!(s.memory_roots.is_empty());
        let m = parse(br#"{"roots":["D:/x"],"memory_roots":["C:/u/.claude/projects/p/Memory"]}"#)
            .unwrap();
        assert_eq!(m.memory_roots, ["c:/u/.claude/projects/p/memory"]);
        for bad in [
            "C:/u/.claude",
            "E:/a/../memory",
            "C:/u/.ssh/memory",
            "memory",
        ] {
            let v = serde_json::json!({"roots":["D:/x"],"memory_roots":[bad]});
            assert!(parse(v.to_string().as_bytes()).is_err());
        }
        assert_eq!((s.light, s.heavy), (5, 2));
    }
}
