//! Narrow read exception for explicitly configured memory directories.
use super::{drive, err, excluded, invalid, Res, REPARSE};
use std::{
    fs::{self, File},
    os::windows::{fs::MetadataExt, io::AsRawHandle},
    path::{Component, Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_SYSTEM,
};

const PRIVATE: u32 = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | REPARSE;
const DENIED: &str =
    "Memory access requires a named ordinary Markdown file under a configured root";

fn key(p: &Path) -> String {
    p.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn prefix<'a>(name: &str, roots: &'a [String]) -> Option<&'a str> {
    roots.iter().map(String::as_str).find(|base| {
        name.strip_prefix(base)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    })
}

pub(super) fn protected(p: &Path) -> bool {
    let roots = &crate::installation::get().memory_roots;
    !roots.is_empty() && prefix(&key(p), roots).is_some()
}

fn permitted(part: &str) -> bool {
    if part.starts_with('.') || invalid(part) || excluded(part, false) {
        return false;
    }
    let name = part.to_lowercase();
    !name.split(['.', '-', '_', ' ']).any(|s| {
        matches!(
            s,
            "auth"
                | "authentication"
                | "oauth"
                | "authkey"
                | "token"
                | "tokens"
                | "secret"
                | "secrets"
                | "rsa"
                | "ed25519"
                | "accesskey"
                | "accesstoken"
                | "password"
                | "passwords"
                | "credential"
                | "credentials"
                | "apikey"
                | "key"
                | "keys"
                | "private"
                | "pem"
                | "env"
                | "cookie"
                | "cookies"
                | "passphrase"
        )
    }) && !crate::installation::get().deny_files.contains(&name)
}

// Validate each component before following it. Do not treat a junction, short
// alias or a path with a shared string prefix as the configured directory.
pub(super) fn resolve(cwd: &Path, roots: &[String]) -> Res<Option<PathBuf>> {
    if roots.is_empty() {
        return Ok(None);
    }
    let name = key(cwd);
    let Some(base) = prefix(&name, roots) else {
        return Ok(None);
    };
    if !drive(cwd, false) {
        return Err(DENIED.into());
    }
    let volume = [u16::from(name.as_bytes()[0]), 58, 92, 0];
    // SAFETY: volume holds the NUL-terminated X:\ drive root. Only a local
    // fixed drive (DRIVE_FIXED) may receive the exception.
    if unsafe { GetDriveTypeW(volume.as_ptr()) } != 3 {
        return Err(DENIED.into());
    }
    let mut path = PathBuf::new();
    for component in cwd.components() {
        path.push(component);
        let part = match component {
            Component::Prefix(_) | Component::RootDir => continue,
            Component::Normal(s) => s.to_str().ok_or(DENIED)?,
            _ => return Err(DENIED.into()),
        };
        let info = path.symlink_metadata().map_err(err)?;
        let attrs = info.file_attributes();
        if !info.is_dir() || attrs & REPARSE != 0 || invalid(part) {
            return Err(DENIED.into());
        }
        if key(&path).len() >= base.len() && (attrs & PRIVATE != 0 || !permitted(part)) {
            return Err(DENIED.into());
        }
    }
    let real = cwd.canonicalize().map_err(err)?;
    if !drive(&real, true) || key(&real) != name {
        return Err(DENIED.into());
    }
    Ok(Some(real))
}

pub(super) fn check_name(root: &Path, name: &str) -> Res<()> {
    let mut path = root.to_owned();
    let mut parts = name.split(['/', '\\']).peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || !permitted(part) {
            return Err(DENIED.into());
        }
        if parts.peek().is_some() {
            path.push(part);
            let meta = fs::symlink_metadata(&path).map_err(err)?;
            if !meta.is_dir() || meta.file_attributes() & PRIVATE != 0 {
                return Err(DENIED.into());
            }
        } else if !part.to_ascii_lowercase().ends_with(".md") {
            return Err(DENIED.into());
        }
    }
    Ok(())
}

pub(super) fn verify(file: &File, name: &str, relative: &Path) -> Res<()> {
    if key(relative) != name.replace('\\', "/").to_lowercase() {
        return Err(DENIED.into());
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is borrowed from the opened file, info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.nNumberOfLinks != 1
        || info.dwFileAttributes & PRIVATE != 0
    {
        return Err(DENIED.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_markdown_requires_plain_single_link_files() {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mem = base.join(".claude/projects/example/memory");
        let sub = mem.join("notes");
        fs::create_dir_all(&sub).unwrap();
        let roots = [key(&mem)];
        assert!(resolve(&mem, &[]).unwrap().is_none());
        assert!(resolve(&mem.join(".."), &roots).is_err());
        assert!(
            resolve(&base.join(".claude/projects/example/memory-old"), &roots)
                .unwrap()
                .is_none()
        );
        assert!(resolve(&sub, &roots).unwrap().is_some());
        let root = resolve(&mem, &roots).unwrap().unwrap();
        let note = sub.join("note.md");
        fs::write(&note, "safe").unwrap();
        assert!(super::super::open_range(&root, "notes/note.md", true).is_ok());
        for n in [
            "settings.json",
            ".hidden.md",
            ".ssh/key.md",
            "notes/../note.md",
            "auth.json.md",
            "api-key.md",
            "secret.md",
            "note.md:extra",
            "a.md.",
        ] {
            assert!(check_name(&root, n).is_err(), "{n}");
        }
        let alias = mem.join("alias.md");
        fs::hard_link(&note, &alias).unwrap();
        assert!(super::super::open_range(&root, "alias.md", true).is_err());
        assert!(super::super::open_range(&root, "notes/note.md", true).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
