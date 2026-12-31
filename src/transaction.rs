//! Edit transactions share Windows byte locks and DPAPI journals with edit_locks.py.
use crate::policy;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr::null,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE},
    Security::Cryptography::{CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB},
    Storage::FileSystem::*,
    System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0},
};

type Before = BTreeMap<String, Option<Vec<u8>>>;
pub(crate) type Stamps = BTreeMap<String, Option<Stamp>>;

// File ID catches same-byte replacements. Last-write time also catches many
// in-place A -> B -> A sequences, but timestamps can be coarse or restored.
// Always compare full bytes as well. Absent -> created -> absent is invisible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct Stamp {
    volume: u32,
    index: u64,
    created: u64,
    modified: u64,
    pub(crate) readonly: bool,
}

impl Stamp {
    fn from_info(info: &BY_HANDLE_FILE_INFORMATION) -> Self {
        let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
        let created = info.ftCreationTime;
        let modified = info.ftLastWriteTime;
        Self {
            volume: info.dwVolumeSerialNumber,
            index: join(info.nFileIndexHigh, info.nFileIndexLow),
            created: join(created.dwHighDateTime, created.dwLowDateTime),
            modified: join(modified.dwHighDateTime, modified.dwLowDateTime),
            readonly: info.dwFileAttributes & FILE_ATTRIBUTE_READONLY != 0,
        }
    }
}

type After = BTreeMap<String, Vec<u8>>;
type Tx<T> = Result<T, String>;
const MAX_FILE: usize = 512 * 1024;
const MAX_BATCH: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

fn error(e: io::Error) -> String {
    e.to_string()
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn offset(key: &str) -> u64 {
    let hash = Sha256::digest(key.as_bytes());
    1 + (u64::from_le_bytes(hash[..8].try_into().unwrap()) & ((1u64 << 62) - 1))
}

fn normalized(path: &Path) -> Tx<String> {
    let p: PathBuf = path.components().collect();
    let s = p.to_str().ok_or("invalid UTF-16 path")?;
    Ok(s.strip_prefix(r"\\?\").unwrap_or(s).replace('/', "\\"))
}

fn plain(dir: &Path) -> Tx<()> {
    let m = dir.symlink_metadata().map_err(error)?;
    if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("directory missing or linked".into());
    }
    Ok(())
}

fn exists(path: &Path) -> Tx<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(error(e)),
    }
}

fn history(root: &Path) -> Tx<PathBuf> {
    let mut dir = PathBuf::from(std::env::var_os("USERPROFILE").ok_or("missing user profile")?);
    if !dir.is_absolute() {
        return Err("invalid user profile".into());
    }
    dir.push("AppData/Local");
    plain(&dir)?;
    let name = digest(fold(&normalized(root)?).as_bytes());
    for part in ["PowerShellPoolMCP", "transactions", name.as_str()] {
        dir.push(part);
        // Do not submit three redundant create requests for every warm transaction.
        if plain(&dir).is_ok() {
            continue;
        }
        if let Err(e) = fs::create_dir(&dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(error(e));
            }
        }
        plain(&dir)?;
    }
    Ok(dir)
}

pub(crate) fn read_stamp(file: &File, expected: &Path) -> Tx<Stamp> {
    verify(file, expected, false)
}

fn verify(file: &File, expected: &Path, dir: bool) -> Tx<Stamp> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let raw = file.as_raw_handle();
    // SAFETY: raw remains owned by file, and both output buffers live through each call.
    if unsafe { GetFileInformationByHandle(raw, &mut info) } == 0 {
        return Err(error(io::Error::last_os_error()));
    }
    let attr = info.dwFileAttributes;
    if (attr & FILE_ATTRIBUTE_DIRECTORY != 0) != dir
        || attr & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!dir && info.nNumberOfLinks != 1)
    {
        return Err("not a regular single-link target".into());
    }
    let final_path = |buf: &mut [u16]| {
        // SAFETY: pass the size in WCHARs, not bytes.
        unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), buf.len() as u32, 0) as usize }
    };
    let mut small = [0u16; 512];
    let mut long;
    let mut n = final_path(&mut small);
    let buf = if n >= small.len() && n <= 32768 {
        long = vec![0u16; n];
        n = final_path(&mut long);
        long.as_slice()
    } else {
        small.as_slice()
    };
    if n == 0 || n >= buf.len() {
        return Err("cannot verify final path".into());
    }
    let actual = String::from_utf16(&buf[..n]).map_err(|_| "invalid UTF-16 path")?;
    let actual = Path::new(actual.strip_prefix(r"\\?\").unwrap_or(&actual));
    if normalized(actual)?.to_lowercase() != normalized(expected)?.to_lowercase()
        || (!dir && actual.file_name() != expected.file_name())
    {
        return Err("unexpected final path".into());
    }
    Ok(Stamp::from_info(&info))
}

fn pin(parent: &Path) -> Tx<File> {
    let f = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)
        .map_err(error)?;
    verify(&f, parent, true)?;
    Ok(f)
}

fn existing(path: &Path, write: bool) -> Tx<Option<(File, Stamp)>> {
    match OpenOptions::new()
        .read(true)
        .write(write)
        .share_mode(if write { 0 } else { FILE_SHARE_READ })
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(f) => {
            let stamp = verify(&f, path, false)?;
            Ok(Some((f, stamp)))
        }
        Err(e) if e.raw_os_error() == Some(2) => Ok(None),
        Err(_) => Err(format!("file busy or conflict: {}", path.display())),
    }
}

fn bytes(file: &mut File) -> Tx<Vec<u8>> {
    file.rewind().map_err(error)?;
    let mut data = Vec::new();
    file.take((MAX_FILE + 1) as u64)
        .read_to_end(&mut data)
        .map_err(error)?;
    if data.len() > MAX_FILE || data.contains(&0) {
        return Err("binary file or size limit".into());
    }
    Ok(data)
}

// Compare the exact byte stream, including EOF, without allocating a second copy.
fn matches_bytes(file: &mut File, expected: &[u8]) -> Tx<bool> {
    file.rewind().map_err(error)?;
    let mut buf = [0u8; 8192];
    for chunk in expected.chunks(buf.len()) {
        let out = &mut buf[..chunk.len()];
        match file.read_exact(out) {
            Ok(()) if out == chunk => (),
            Ok(()) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(error(e)),
        }
    }
    Ok(file.read(&mut buf[..1]).map_err(error)? == 0)
}

// A short write can leave a prefix of our edit followed by the old suffix.
// Never restore a backup over bytes that this transaction cannot account for.
#[derive(Default)]
struct Progress {
    written: usize,
    resized: bool,
}

impl Progress {
    fn owns(&self, current: &[u8], before: &[u8], after: &[u8]) -> bool {
        if self.resized {
            return current == after;
        }
        let n = self.written;
        current.len() == before.len().max(n)
            && current.starts_with(&after[..n])
            && current[n..] == before[n.min(before.len())..]
    }
}

fn write_checked(file: &mut File, data: &[u8], progress: &mut Progress) -> Tx<()> {
    file.rewind().map_err(error)?;
    while progress.written < data.len() {
        match file.write(&data[progress.written..]) {
            Ok(0) => return Err("short transaction write".into()),
            Ok(n) => progress.written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(error(e)),
        }
    }
    file.set_len(data.len() as u64).map_err(error)?;
    progress.resized = true;
    file.sync_all().map_err(error)?;
    if !matches_bytes(file, data)? {
        return Err("file verification failed".into());
    }
    Ok(())
}

fn undo_creation(file: &File) -> Tx<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: only called on our still-exclusive CREATE_NEW handle. Never unlink by pathname.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    if ok == 0 {
        return Err(error(io::Error::last_os_error()));
    }
    Ok(())
}

fn position(pos: u64) -> OVERLAPPED {
    OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: pos as u32,
                OffsetHigh: (pos >> 32) as u32,
            },
        },
        ..Default::default()
    }
}

// Locks other than the short marker lock live until the owning handle is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Shared,
    Exclusive,
}

fn path_mode(name: &str, writes: Option<&After>) -> LockMode {
    if writes.is_some_and(|targets| targets.contains_key(name)) {
        LockMode::Exclusive
    } else {
        LockMode::Shared
    }
}

// The marker and journal liveness probes must always exclude other holders.
fn acquire(file: &File, pos: u64, deadline: Option<Instant>) -> Tx<bool> {
    acquire_mode(file, pos, deadline, LockMode::Exclusive)
}

fn acquire_mode(file: &File, pos: u64, deadline: Option<Instant>, mode: LockMode) -> Tx<bool> {
    let flags = match mode {
        LockMode::Exclusive => LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
        LockMode::Shared => LOCKFILE_FAIL_IMMEDIATELY,
    };
    // Byte zero only protects marker operations. A fixed 2 ms sleep on every
    // collision serializes short, otherwise unrelated commits into slow waves.
    let mut delay = Duration::from_micros(if pos == 0 { 50 } else { 250 });
    loop {
        // SAFETY: this handle uses synchronous I/O; the position is valid for the entire call.
        let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut position(pos)) };
        if ok != 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(33) {
            return Err(error(e));
        }
        let Some(until) = deadline else {
            return Ok(false);
        };
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("workspace busy".into());
        }
        thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(Duration::from_millis(2));
    }
}

struct Locks {
    file: File,
    dir: PathBuf,
}

impl Locks {
    // Pick the final mode for every byte before acquiring anything. All
    // processes use the same global order, including exclusive-only clients.
    fn plan(names: &[String], writes: Option<&After>) -> Tx<BTreeMap<u64, LockMode>> {
        if names.is_empty() || names.len() > 24 {
            return Err("expected 1..24 files".into());
        }
        let mut keys = BTreeMap::new();
        for n in names {
            policy::validate(n)?;
            let key = offset(&format!("path:{}", fold(n)));
            if keys.insert(key, path_mode(n, writes)).is_some() {
                return Err("ambiguous or repeated source".into());
            }
        }
        Ok(keys)
    }

    fn take(root: &Path, names: &[String], writes: Option<&After>) -> Tx<Self> {
        let keys = Self::plan(names, writes)?;
        let dir = history(root)?;
        let path = dir.join("lock");
        let until = Instant::now() + TIMEOUT;
        let file = loop {
            match OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)
            {
                Ok(f) => break f,
                Err(e) if e.raw_os_error() == Some(32) && Instant::now() < until => {
                    thread::sleep(Duration::from_millis(4))
                }
                Err(e) => return Err(error(e)),
            }
        };
        verify(&file, &path, false)?;
        for (pos, mode) in keys {
            acquire_mode(&file, pos, Some(until), mode)?;
        }
        let guard = Self { file, dir };
        guard.marker(|| guard.check())?;
        Ok(guard)
    }

    fn marker<T>(&self, op: impl FnOnce() -> Tx<T>) -> Tx<T> {
        acquire(&self.file, 0, Some(Instant::now() + TIMEOUT))?;
        let result = op();
        // SAFETY: matched by acquire(0) on this same synchronous handle.
        if unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut position(0)) } == 0 {
            return Err(error(io::Error::last_os_error()));
        }
        result
    }

    fn check(&self) -> Tx<()> {
        let pending = self.dir.join("pending.bin");
        if !exists(&pending)? {
            return Ok(());
        }
        plain(&pending).map_err(|_| "recovery required; inspect legacy pending.bin")?;
        let mut count = 0;
        for row in fs::read_dir(&pending).map_err(error)? {
            let path = row.map_err(error)?.path();
            let stem = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".bin"))
                .ok_or("recovery required; invalid pending journal")?;
            if stem.len() != 32
                || !stem
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || acquire(&self.file, offset(&format!("txn:{stem}")), None)?
            {
                return Err(format!("recovery required; inspect pending.bin/{stem}.bin"));
            }
            count += 1;
        }
        if count == 0 {
            return Err("recovery required; empty pending marker".into());
        }
        Ok(())
    }

    fn begin(&self, ticket: &str, encrypted: &[u8]) -> Tx<PathBuf> {
        let pending = self.dir.join("pending.bin");
        let path = pending.join(format!("{ticket}.bin"));
        let staged = self.dir.join(format!("{ticket}.staging"));
        {
            let mut file = File::create_new(&staged).map_err(error)?;
            file.write_all(encrypted).map_err(error)?;
            file.sync_all().map_err(error)?;
        }
        self.marker(|| {
            self.check()?;
            if !acquire(&self.file, offset(&format!("txn:{ticket}")), None)? {
                return Err("transaction busy".into());
            }
            if !exists(&pending)? {
                let idle = self.dir.join("empty-journal");
                let reuse = exists(&idle)?;
                if reuse {
                    plain(&idle)?;
                    if fs::read_dir(&idle).map_err(error)?.next().is_some() {
                        return Err("unexpected journal contents".into());
                    }
                }
                // Publish a complete first entry with one directory rename.
                let prepared = self.dir.join(format!("{ticket}.preparing"));
                if reuse {
                    move_new(&idle, &prepared)?;
                } else {
                    fs::create_dir(&prepared).map_err(error)?;
                }
                plain(&prepared)?;
                move_new(&staged, &prepared.join(format!("{ticket}.bin")))?;
                return move_new(&prepared, &pending);
            }
            plain(&pending)?;
            move_new(&staged, &path)
        })?;
        Ok(path)
    }

    fn finish(&self, pending: &Path, ticket: &str, status: &str, published: &mut bool) -> Tx<()> {
        self.marker(|| {
            let parent = self.dir.join("pending.bin");
            move_new(pending, &self.dir.join(format!("{ticket}.{status}")))?;
            *published = true;
            if fs::read_dir(&parent).map_err(error)?.next().is_none() {
                move_new(&parent, &self.dir.join("empty-journal"))?;
            }
            Ok(())
        })
    }
}

fn move_new(from: &Path, to: &Path) -> Tx<()> {
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let src = wide(from);
    let dst = wide(to);
    // SAFETY: paths are NUL terminated. MoveFileW never replaces an existing receipt.
    if unsafe { MoveFileW(src.as_ptr(), dst.as_ptr()) } == 0 {
        return Err(error(io::Error::last_os_error()));
    }
    Ok(())
}

fn protect(mut plain: Vec<u8>) -> Tx<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let label: Vec<u16> = "pwsh_pool\0".encode_utf16().collect();
    // SAFETY: input and label remain live during the call. DPAPI allocates the result.
    if unsafe {
        CryptProtectData(
            &input,
            label.as_ptr(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    } == 0
    {
        return Err(error(io::Error::last_os_error()));
    }
    if output.pbData.is_null() {
        return Err("empty DPAPI journal".into());
    }
    // SAFETY: copy the returned buffer before freeing it with LocalFree.
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(bytes)
}

pub fn snapshot(root: &Path, names: &[String]) -> Tx<(String, Before, Stamps)> {
    let identity = policy::workspace(root, false)?;
    let _locks = Locks::take(root, names, None)?;
    let mut saved = BTreeMap::new();
    let mut stamps = Stamps::new();
    let mut opened = Vec::new();
    let mut total = 0;
    for name in names {
        let path = policy::target(root, name)?;
        let (data, stamp) = if let Some((mut f, stamp)) = existing(&path, false)? {
            let bytes = bytes(&mut f)?;
            total += bytes.len();
            if total > MAX_BATCH {
                return Err("batch input limit".into());
            }
            opened.push(f);
            (Some(bytes), Some(stamp))
        } else {
            (None, None)
        };
        stamps.insert(name.clone(), stamp);
        saved.insert(name.clone(), data);
    }
    Ok((identity, saved, stamps))
}

fn confirm_dependencies(
    root: &Path,
    before: &Before,
    stamps: &Stamps,
    after: &After,
    files: &mut BTreeMap<String, File>,
) -> Tx<()> {
    if before.len() == after.len() {
        return Ok(());
    }
    for (name, saved) in before {
        if after.contains_key(name) {
            continue;
        }
        let path = policy::target(root, name)?;
        let valid = match (files.get_mut(name), saved, stamps.get(name)) {
            (Some(f), Some(data), Some(Some(stamp))) => {
                verify(f, &path, false)? == *stamp && matches_bytes(f, data)?
            }
            (None, None, Some(None)) => !exists(&path)?,
            _ => false,
        };
        if !valid {
            return Err(format!("version conflict: dependency changed: {name}"));
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct CommitOutcome {
    pub receipt: String,
    pub cleanup_error: Option<String>,
}

pub fn commit(
    root: &Path,
    identity: &str,
    before: &Before,
    stamps: &Stamps,
    after: &After,
    preview: bool,
) -> Tx<CommitOutcome> {
    // The batch depends on the entire snapshot, not only its write subset.
    if after.is_empty() || after.keys().any(|name| !before.contains_key(name)) {
        return Err("missing edit or target outside snapshot".into());
    }
    let names = before.keys().cloned().collect::<Vec<_>>();
    if names.len() > 24
        || after.values().any(|b| b.len() > MAX_FILE || b.contains(&0))
        || after.values().map(Vec::len).sum::<usize>() > MAX_BATCH
    {
        return Err("batch output limit or binary data".into());
    }
    if policy::workspace(root, !preview)? != identity {
        return Err("branch or revision changed; read again".into());
    }
    let writes = (!preview).then_some(after);
    let locks = Locks::take(root, &names, writes)?;
    policy::confirm(root, identity)?;
    let mut files = BTreeMap::<String, File>::new();
    let mut backup = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    let mut parents = Vec::new();
    for (name, saved) in before {
        let path = policy::target(root, name)?;
        let mut handle = existing(&path, path_mode(name, writes) == LockMode::Exclusive)?;
        let unchanged = match (handle.as_mut(), saved.as_deref(), stamps.get(name)) {
            (Some((f, actual)), Some(data), Some(Some(expected))) => {
                *actual == *expected && matches_bytes(f, data)?
            }
            (None, None, Some(None)) => true,
            _ => false,
        };
        if !unchanged {
            return Err(format!(
                "version conflict: {name}; entire batch stopped, review current files"
            ));
        }
        if let Some((f, _)) = handle {
            files.insert(name.clone(), f);
        }
        if !preview {
            if let Some(body) = after.get(name) {
                backup.insert(name, saved.as_ref().map(|data| STANDARD.encode(data)));
                hashes.insert(name, digest(body));
            }
        }
    }
    if preview {
        return Ok(CommitOutcome {
            receipt: String::new(),
            cleanup_error: None,
        });
    }
    let ticket = Uuid::new_v4().simple().to_string();
    let record = json!({"receipt":ticket,"root":normalized(root)?,"before":backup,"after":hashes});
    let pending = locks.begin(
        &ticket,
        &protect(serde_json::to_vec(&record).map_err(|e| e.to_string())?)?,
    )?;
    let mut touched = Vec::new();
    let mut finalized = false;
    let write_result = (|| -> Tx<()> {
        policy::confirm(root, identity)?;
        confirm_dependencies(root, before, stamps, after, &mut files)?;
        for (name, body) in after {
            let path = policy::target(root, name)?;
            let is_new = !files.contains_key(name);
            if is_new {
                parents.push(pin(path.parent().ok_or("missing parent")?)?);
                let created = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
                    .share_mode(0)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&path)
                    .map_err(|_| format!("creation conflict: {name}"))?;
                files.insert(name.clone(), created);
            }
            let f = files.get_mut(name).ok_or("missing transaction handle")?;
            if !is_new && Some(verify(f, &path, false)?) != stamps.get(name).copied().flatten() {
                return Err(format!("version conflict: target changed: {name}"));
            }
            touched.push((name, Progress::default()));
            if is_new {
                verify(f, &path, false)?;
            }
            let (_, progress) = touched.last_mut().ok_or("missing write state")?;
            write_checked(f, body, progress)?;
        }
        policy::confirm(root, identity)?;
        for (name, body) in after {
            let f = files.get_mut(name).ok_or("missing transaction handle")?;
            verify(f, &policy::target(root, name)?, false)?;
            if !matches_bytes(f, body)? {
                return Err("final readback mismatch".into());
            }
        }
        confirm_dependencies(root, before, stamps, after, &mut files)?;
        locks.finish(&pending, &ticket, "done", &mut finalized)
    })();
    if let Err(problem) = write_result {
        if finalized {
            // The done receipt was published. Retiring its directory can fail
            // independently, and must not trigger a rollback or another edit.
            return Ok(CommitOutcome {
                receipt: ticket,
                cleanup_error: Some(problem),
            });
        }
        let mut failed = Vec::new();
        for (name, progress) in touched.into_iter().rev() {
            let restored = (|| -> Tx<()> {
                let f = files.get_mut(name).ok_or("missing rollback handle")?;
                let old = before.get(name).ok_or("missing backup")?.as_deref();
                let new = after.get(name).ok_or("missing edit")?;
                verify(f, &policy::target(root, name)?, false)?;
                if !progress.owns(&bytes(f)?, old.unwrap_or_default(), new) {
                    return Err("unexpected bytes during rollback".into());
                }
                match old {
                    Some(data) => write_checked(f, data, &mut Progress::default()),
                    None => undo_creation(f),
                }
            })();
            if restored.is_err() {
                failed.push(name.as_str());
            }
        }
        if !failed.is_empty() {
            return Err(format!(
                "recovery required: {} ({ticket})",
                failed.join(", ")
            ));
        }
        if let Err(cleanup) = locks.finish(&pending, &ticket, "aborted", &mut finalized) {
            return Err(format!(
                "rolled back; journal cleanup failed; inspect receipt {ticket}: {cleanup}"
            ));
        }
        return Err(format!("write failed, rolled back: {problem}"));
    }
    Ok(CommitOutcome {
        receipt: ticket,
        cleanup_error: None,
    })
}

// The Python lock namespace uses str.casefold(), not lowercase. Keep the special
// folds from CPython 3.14, and lowercase character by character for other scalars.
pub(crate) fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{13a0}'..='\u{13f5}' => out.push(ch),
            '\u{13f8}'..='\u{13fd}' | '\u{ab70}'..='\u{abbf}' => out.extend(ch.to_uppercase()),
            '\u{b5}' => out.push('\u{3bc}'),
            '\u{df}' | '\u{1e9e}' => out.push_str("\u{73}\u{73}"),
            '\u{149}' => out.push_str("\u{2bc}\u{6e}"),
            '\u{17f}' => out.push('\u{73}'),
            '\u{1f0}' => out.push_str("\u{6a}\u{30c}"),
            '\u{345}' | '\u{1fbe}' => out.push('\u{3b9}'),
            '\u{390}' | '\u{1fd3}' => out.push_str("\u{3b9}\u{308}\u{301}"),
            '\u{3b0}' | '\u{1fe3}' => out.push_str("\u{3c5}\u{308}\u{301}"),
            '\u{3c2}' => out.push('\u{3c3}'),
            '\u{3d0}' => out.push('\u{3b2}'),
            '\u{3d1}' => out.push('\u{3b8}'),
            '\u{3d5}' => out.push('\u{3c6}'),
            '\u{3d6}' => out.push('\u{3c0}'),
            '\u{3f0}' => out.push('\u{3ba}'),
            '\u{3f1}' => out.push('\u{3c1}'),
            '\u{3f5}' => out.push('\u{3b5}'),
            '\u{587}' => out.push_str("\u{565}\u{582}"),
            '\u{1c80}' => out.push('\u{432}'),
            '\u{1c81}' => out.push('\u{434}'),
            '\u{1c82}' => out.push('\u{43e}'),
            '\u{1c83}' => out.push('\u{441}'),
            '\u{1c84}' | '\u{1c85}' => out.push('\u{442}'),
            '\u{1c86}' => out.push('\u{44a}'),
            '\u{1c87}' => out.push('\u{463}'),
            '\u{1c88}' => out.push('\u{a64b}'),
            '\u{1e96}' => out.push_str("\u{68}\u{331}"),
            '\u{1e97}' => out.push_str("\u{74}\u{308}"),
            '\u{1e98}' => out.push_str("\u{77}\u{30a}"),
            '\u{1e99}' => out.push_str("\u{79}\u{30a}"),
            '\u{1e9a}' => out.push_str("\u{61}\u{2be}"),
            '\u{1e9b}' => out.push('\u{1e61}'),
            '\u{1f50}' => out.push_str("\u{3c5}\u{313}"),
            '\u{1f52}' => out.push_str("\u{3c5}\u{313}\u{300}"),
            '\u{1f54}' => out.push_str("\u{3c5}\u{313}\u{301}"),
            '\u{1f56}' => out.push_str("\u{3c5}\u{313}\u{342}"),
            '\u{1f80}' | '\u{1f88}' => out.push_str("\u{1f00}\u{3b9}"),
            '\u{1f81}' | '\u{1f89}' => out.push_str("\u{1f01}\u{3b9}"),
            '\u{1f82}' | '\u{1f8a}' => out.push_str("\u{1f02}\u{3b9}"),
            '\u{1f83}' | '\u{1f8b}' => out.push_str("\u{1f03}\u{3b9}"),
            '\u{1f84}' | '\u{1f8c}' => out.push_str("\u{1f04}\u{3b9}"),
            '\u{1f85}' | '\u{1f8d}' => out.push_str("\u{1f05}\u{3b9}"),
            '\u{1f86}' | '\u{1f8e}' => out.push_str("\u{1f06}\u{3b9}"),
            '\u{1f87}' | '\u{1f8f}' => out.push_str("\u{1f07}\u{3b9}"),
            '\u{1f90}' | '\u{1f98}' => out.push_str("\u{1f20}\u{3b9}"),
            '\u{1f91}' | '\u{1f99}' => out.push_str("\u{1f21}\u{3b9}"),
            '\u{1f92}' | '\u{1f9a}' => out.push_str("\u{1f22}\u{3b9}"),
            '\u{1f93}' | '\u{1f9b}' => out.push_str("\u{1f23}\u{3b9}"),
            '\u{1f94}' | '\u{1f9c}' => out.push_str("\u{1f24}\u{3b9}"),
            '\u{1f95}' | '\u{1f9d}' => out.push_str("\u{1f25}\u{3b9}"),
            '\u{1f96}' | '\u{1f9e}' => out.push_str("\u{1f26}\u{3b9}"),
            '\u{1f97}' | '\u{1f9f}' => out.push_str("\u{1f27}\u{3b9}"),
            '\u{1fa0}' | '\u{1fa8}' => out.push_str("\u{1f60}\u{3b9}"),
            '\u{1fa1}' | '\u{1fa9}' => out.push_str("\u{1f61}\u{3b9}"),
            '\u{1fa2}' | '\u{1faa}' => out.push_str("\u{1f62}\u{3b9}"),
            '\u{1fa3}' | '\u{1fab}' => out.push_str("\u{1f63}\u{3b9}"),
            '\u{1fa4}' | '\u{1fac}' => out.push_str("\u{1f64}\u{3b9}"),
            '\u{1fa5}' | '\u{1fad}' => out.push_str("\u{1f65}\u{3b9}"),
            '\u{1fa6}' | '\u{1fae}' => out.push_str("\u{1f66}\u{3b9}"),
            '\u{1fa7}' | '\u{1faf}' => out.push_str("\u{1f67}\u{3b9}"),
            '\u{1fb2}' => out.push_str("\u{1f70}\u{3b9}"),
            '\u{1fb3}' | '\u{1fbc}' => out.push_str("\u{3b1}\u{3b9}"),
            '\u{1fb4}' => out.push_str("\u{3ac}\u{3b9}"),
            '\u{1fb6}' => out.push_str("\u{3b1}\u{342}"),
            '\u{1fb7}' => out.push_str("\u{3b1}\u{342}\u{3b9}"),
            '\u{1fc2}' => out.push_str("\u{1f74}\u{3b9}"),
            '\u{1fc3}' | '\u{1fcc}' => out.push_str("\u{3b7}\u{3b9}"),
            '\u{1fc4}' => out.push_str("\u{3ae}\u{3b9}"),
            '\u{1fc6}' => out.push_str("\u{3b7}\u{342}"),
            '\u{1fc7}' => out.push_str("\u{3b7}\u{342}\u{3b9}"),
            '\u{1fd2}' => out.push_str("\u{3b9}\u{308}\u{300}"),
            '\u{1fd6}' => out.push_str("\u{3b9}\u{342}"),
            '\u{1fd7}' => out.push_str("\u{3b9}\u{308}\u{342}"),
            '\u{1fe2}' => out.push_str("\u{3c5}\u{308}\u{300}"),
            '\u{1fe4}' => out.push_str("\u{3c1}\u{313}"),
            '\u{1fe6}' => out.push_str("\u{3c5}\u{342}"),
            '\u{1fe7}' => out.push_str("\u{3c5}\u{308}\u{342}"),
            '\u{1ff2}' => out.push_str("\u{1f7c}\u{3b9}"),
            '\u{1ff3}' | '\u{1ffc}' => out.push_str("\u{3c9}\u{3b9}"),
            '\u{1ff4}' => out.push_str("\u{3ce}\u{3b9}"),
            '\u{1ff6}' => out.push_str("\u{3c9}\u{342}"),
            '\u{1ff7}' => out.push_str("\u{3c9}\u{342}\u{3b9}"),
            '\u{fb00}' => out.push_str("\u{66}\u{66}"),
            '\u{fb01}' => out.push_str("\u{66}\u{69}"),
            '\u{fb02}' => out.push_str("\u{66}\u{6c}"),
            '\u{fb03}' => out.push_str("\u{66}\u{66}\u{69}"),
            '\u{fb04}' => out.push_str("\u{66}\u{66}\u{6c}"),
            '\u{fb05}' | '\u{fb06}' => out.push_str("\u{73}\u{74}"),
            '\u{fb13}' => out.push_str("\u{574}\u{576}"),
            '\u{fb14}' => out.push_str("\u{574}\u{565}"),
            '\u{fb15}' => out.push_str("\u{574}\u{56b}"),
            '\u{fb16}' => out.push_str("\u{57e}\u{576}"),
            '\u{fb17}' => out.push_str("\u{574}\u{56d}"),
            _ => out.extend(ch.to_lowercase()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_read_plan_keeps_legacy_offsets_and_order() {
        let names = [String::from("Common.rs"), String::from("item.rs")];
        let writes = After::from([(names[1].clone(), vec![1u8])]);
        let plan = Locks::plan(&names, Some(&writes)).unwrap();
        assert_eq!(plan[&offset("path:common.rs")], LockMode::Shared);
        assert_eq!(plan[&offset("path:item.rs")], LockMode::Exclusive);
        let reversed = [names[1].clone(), names[0].clone()];
        assert_eq!(Locks::plan(&reversed, Some(&writes)).unwrap(), plan);
        assert!(Locks::plan(&names, None)
            .unwrap()
            .values()
            .all(|m| *m == LockMode::Shared));
        let aliases = [names[0].clone(), String::from("common.rs")];
        assert!(Locks::plan(&aliases, Some(&writes)).is_err());
    }

    #[test]
    fn stamp_detects_replacement_and_rewrite_but_ignores_reads() {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let base = Stamp::from_info(&info);
        info.ftLastAccessTime.dwLowDateTime = 1;
        assert_eq!(Stamp::from_info(&info), base);
        info.nFileIndexHigh = 1;
        assert_ne!(Stamp::from_info(&info), base);
        info.nFileIndexHigh = 0;
        info.ftLastWriteTime.dwLowDateTime = 1;
        assert_ne!(Stamp::from_info(&info), base);
        info.ftLastWriteTime.dwLowDateTime = 0;
        info.dwVolumeSerialNumber = 2;
        assert_ne!(Stamp::from_info(&info), base);
        info.dwVolumeSerialNumber = 0;
        info.ftCreationTime.dwHighDateTime = 1;
        assert_ne!(Stamp::from_info(&info), base);
    }

    #[test]
    fn rollback_preserves_unexpected_bytes() {
        let partial = Progress {
            written: 2,
            resized: false,
        };
        assert!(partial.owns(b"XYc", b"abc", b"XYZ"));
        assert!(!partial.owns(b"XY!", b"abc", b"XYZ"));
        assert!(!partial.owns(b"XY", b"abc", b"XYZ"));
        assert!(partial.owns(b"XY", b"", b"XYZ"));
        assert!(!partial.owns(b"XY!", b"", b"XYZ"));
        let complete = Progress {
            written: 2,
            resized: true,
        };
        assert!(complete.owns(b"XY", b"abc", b"XY"));
        assert!(!complete.owns(b"XYc", b"abc", b"XY"));
        assert!(!complete.owns(b"X!", b"abc", b"XY"));
    }

    #[test]
    fn lock_names() {
        assert_eq!(fold("船/Example.gd"), "船/example.gd");
        assert_eq!(fold("Straße/ΟΣ/Ꭰ/ꭰ"), "strasse/οσ/Ꭰ/Ꭰ");
        assert_eq!(
            normalized(Path::new("E:/Workspaces/demo/")).unwrap(),
            r"E:\Workspaces\demo"
        );
        // Cross-runtime vectors obtained from the original Python naming algorithm.
        assert_eq!(offset("path:船/example.gd"), 3176870869627089013);
        assert_eq!(
            offset("txn:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            3066486788900220447
        );
        let key = normalized(Path::new("E:/Workspaces/示例")).unwrap();
        assert_eq!(
            digest(fold(&key).as_bytes()),
            "a4da85ae90d39bb267a8da90f5b602f4d2ab97ee5f645ad39da65d4e21c6da68"
        );
    }
}
