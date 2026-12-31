//! Machine-wide shell job limits. Names contain no command or workspace data.
use regex::Regex;
use std::cell::Cell;
use std::io;
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::rc::Rc;
use std::sync::LazyLock;
use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

// Parse only executable positions, not filenames or search patterns in arguments.
// This is a scheduling hint. It does not authorize command execution.
#[derive(Default)]
pub struct Work {
    pub heavy: bool,
    pub godot: bool,
    pub cad: bool,
}
fn program(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or("");
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".cmd"))
        .unwrap_or(name)
}
fn inspect(words: &[String], work: &mut Work) {
    let mut words = words;
    while words
        .first()
        .is_some_and(|w| matches!(w.as_str(), "exec" | "env" | "call") || w.contains('='))
    {
        words = &words[1..];
    }
    let Some(first) = words.first() else { return };
    let mut exe = program(first);
    let mut args = &words[1..];
    if matches!(
        exe,
        "pwsh"
            | "powershell"
            | "python"
            | "python3"
            | "py"
            | "npx"
            | "bash"
            | "sh"
            | "start-process"
    ) {
        args = &args[args.iter().take_while(|w| w.starts_with('-')).count()..];
        let Some(actual) = args.first() else { return };
        exe = program(actual);
        args = &args[1..];
    }
    static GODOT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^godot(?:[0-9_-][\w.-]*)?$").unwrap());
    let engine = GODOT.is_match(exe)
        || matches!(exe, "gut_cmdln.gd" | "run_tests.ps1" | "check_project.ps1");
    work.godot |= engine;
    let arg = args.first().map(String::as_str).unwrap_or("");
    // Match program positions only. For opaque wrappers the caller can set
    // heavy or memory_mb without exposing or scanning script contents.
    static CAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:sldworks|solidworks|swmotion|swsimulation|cwrstar|ansys\d*|fluent|abaqus|freecad(?:cmd)?|acad|inventor|swn\.py|calcjob\.py|(?:solidworks|sldworks|sw_motion|sw_simulation)(?:_[-\w]+)?\.(?:py|ps1))$").unwrap()
    });
    let release = exe == "swn.py" && matches!(arg, "quit" | "close" | "stop" | "status");
    work.cad |= !release && CAD.is_match(exe);
    work.heavy |= engine
        || work.cad
        || match exe {
            "msbuild" | "rustc" | "ninja" | "blender" | "pytest" | "vitest" | "tsc"
            | "playwright" => true,
            "cargo" | "go" | "dotnet" => {
                matches!(arg, "build" | "test" | "check" | "clippy" | "publish")
            }
            "npm" | "yarn" | "pnpm" | "bun" => {
                let sub = if arg == "run" {
                    args.get(1).map(String::as_str).unwrap_or("")
                } else {
                    arg
                };
                matches!(
                    sub.split(':').next().unwrap_or(""),
                    "build" | "test" | "check" | "lint" | "ci" | "install"
                )
            }
            "cmake" => arg == "--build",
            "node" => arg == "--test",
            _ => false,
        };
}
pub fn classify(command: &str) -> Work {
    let mut result = Work::default();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for c in command.chars().chain(['\n']) {
        if let Some(q) = quote {
            if q == c {
                quote = None
            } else {
                word.push(c)
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c)
        } else if c.is_whitespace() || matches!(c, ';' | '&' | '|') {
            if !word.is_empty() {
                words.push(word.to_ascii_lowercase());
                word.clear()
            }
            if matches!(c, ';' | '&' | '|' | '\n') {
                inspect(&words, &mut result);
                words.clear();
            }
        } else {
            word.push(c)
        }
    }
    result
}
// GlobalMemoryStatusEx reports reclaimable physical memory and the remaining
// commit budget of this process (at most the system-wide remaining commit).
#[repr(C)]
#[derive(Default)]
struct MemoryStatus {
    length: u32,
    load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page: u64,
    avail_page: u64,
    total_virtual: u64,
    avail_virtual: u64,
    extended_virtual: u64,
}

#[derive(Clone, Copy)]
pub struct Memory {
    physical: u64,
    commit: u64,
    request: u64,
}

impl Memory {
    const PHYSICAL_FLOOR: u64 = 512;
    const COMMIT_FLOOR: u64 = 768;

    pub fn sample(request: u64) -> Result<Self, String> {
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
        }
        let mut m = MemoryStatus {
            length: std::mem::size_of::<MemoryStatus>() as u32,
            ..Default::default()
        };
        // SAFETY: m matches MEMORYSTATUSEX and remains writable through this call.
        if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
            return Err(format!(
                "GlobalMemoryStatusEx: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self {
            physical: m.avail_phys >> 20,
            commit: m.avail_page >> 20,
            request,
        })
    }

    pub fn report(self) -> serde_json::Value {
        serde_json::json!({
            "physical_free_mb":self.physical, "commit_free_mb":self.commit,
            "physical_floor_mb":Self::PHYSICAL_FLOOR, "commit_floor_mb":Self::COMMIT_FLOOR,
            "requested_mb":self.request
        })
    }

    // Reserve an integer share of the global heavy pool, rounded up. Concurrent
    // admissions seeing the same sample cannot all spend the same headroom.
    pub fn slots(self, count: usize) -> Option<usize> {
        let budget = self
            .physical
            .saturating_sub(Self::PHYSICAL_FLOOR)
            .min(self.commit.saturating_sub(Self::COMMIT_FLOOR));
        if self.request > budget || budget == 0 {
            return None;
        }
        Some((self.request * count as u64).div_ceil(budget).max(1) as usize)
    }
}

pub fn resource(cwd: &str) -> String {
    use sha2::{Digest, Sha256};
    let dir = std::path::Path::new(cwd);
    let root = dir
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(dir);
    let key = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_owned())
        .to_string_lossy()
        .to_lowercase();
    format!(
        r"Global\PwshPool.Godot.{:x}",
        Sha256::digest(key.as_bytes())
    )
}

// Win32 mutexes allow recursive acquisition. Never let a worker take a second
// permit, including one from a different class, while it holds the first.
thread_local! {
    static HELD: Cell<bool> = const { Cell::new(false) };
}

#[must_use]
pub struct Permit {
    handle: OwnedHandle,
    extra: Vec<OwnedHandle>,
    resource: Option<OwnedHandle>,
    // ReleaseMutex must run on the thread which acquired the mutex.
    _thread: PhantomData<Rc<()>>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        // SAFETY: the handle is live and only the owning thread can drop it.
        unsafe { ReleaseMutex(self.handle.as_raw_handle()) };
        for handle in &self.extra {
            unsafe { ReleaseMutex(handle.as_raw_handle()) };
        }
        if let Some(handle) = &self.resource {
            unsafe { ReleaseMutex(handle.as_raw_handle()) };
        }
        HELD.set(false);
    }
}

pub fn try_acquire(
    heavy: bool,
    interactive: bool,
    resource: Option<&str>,
    slots: usize,
) -> Result<Option<Permit>, String> {
    let cfg = crate::installation::get();
    let (name, count) = if interactive {
        (r"Global\PwshPool.Capacity.v1.interactive", cfg.interactive)
    } else if heavy {
        (r"Global\PwshPool.Capacity.v1.heavy", cfg.heavy)
    } else {
        (r"Global\PwshPool.Capacity.v1.light", cfg.light)
    };
    let Some(mut permit) = try_slots(name, count, slots)? else {
        return Ok(None);
    };
    if let Some(workspace) = resource {
        let h = open_slot(workspace, 0)?;
        // SAFETY: the caller owns this new non-inheritable handle.
        match unsafe { WaitForSingleObject(h.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => permit.resource = Some(h),
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error().to_string()),
        }
    }
    Ok(Some(permit))
}

impl Permit {
    // Only the admission thread calls this, while it owns an interactive slot.
    // Keep the original slot until a long slot is available.
    pub fn promote(&mut self) -> bool {
        for i in 0..crate::installation::get().light {
            let Ok(h) = open_slot(r"Global\PwshPool.Capacity.v1.light", i) else {
                return false;
            };
            // SAFETY: both mutexes are owned and released on this thread.
            if matches!(
                unsafe { WaitForSingleObject(h.as_raw_handle(), 0) },
                WAIT_OBJECT_0 | WAIT_ABANDONED
            ) {
                unsafe { ReleaseMutex(self.handle.as_raw_handle()) };
                self.handle = h;
                return true;
            }
        }
        false
    }
}

fn open_slot(prefix: &str, index: usize) -> Result<OwnedHandle, String> {
    let name: Vec<u16> = format!("{prefix}.{index}\0").encode_utf16().collect();
    // SAFETY: the name is terminated and live, default security gives us a
    // non-inheritable handle, and ownership transfers to OwnedHandle once.
    unsafe {
        let raw = CreateMutexW(null(), 0, name.as_ptr());
        if raw.is_null() {
            return Err(format!("Open job slot: {}", io::Error::last_os_error()));
        }
        Ok(OwnedHandle::from_raw_handle(raw))
    }
}

fn try_slots(prefix: &str, limit: usize, slots: usize) -> Result<Option<Permit>, String> {
    if HELD.get() || slots == 0 || slots > limit {
        return Ok(None);
    }
    let mut permit: Option<Permit> = None;
    for index in 0..limit {
        let handle = open_slot(prefix, index)?;
        // SAFETY: the handle stays open for the duration of this zero-time wait.
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
            // No mutable shared data to recover when an owner dies.
            WAIT_OBJECT_0 | WAIT_ABANDONED => {
                // Visit each slot at most once. The permit releases every
                // partial acquisition on failure; no waits while holding one.
                if let Some(p) = &mut permit {
                    p.extra.push(handle);
                } else {
                    HELD.set(true);
                    permit = Some(Permit {
                        handle,
                        extra: Vec::new(),
                        resource: None,
                        _thread: PhantomData,
                    });
                }
                if permit.as_ref().is_some_and(|p| 1 + p.extra.len() == slots) {
                    return Ok(permit);
                }
            }
            WAIT_TIMEOUT => continue,
            _ => return Err(format!("Wait for job slot: {}", io::Error::last_os_error())),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use uuid::Uuid;

    #[test]
    fn classifies_commands_with_paths_and_wrappers() {
        for cmd in [
            r"& 'C:\Program Files\Godot_v4.5-stable_win64_console.exe' --headless",
            "godot4 --path game",
            "pwsh -File tools/run_tests.ps1",
            "cd app && npm.cmd run test:unit",
            "python -m pytest tests",
            "cargo test --locked",
            "npx --no-install vitest run",
            r#"Start-Process -FilePath "C:\Program Files\SOLIDWORKS\SLDWORKS.exe""#,
            "python -u swn.py launch Cx",
            "python tools/sw_motion_probe.py",
            "ansys241.exe -b",
            r#""C:\Program Files\CMake\cmake.exe" --build out"#,
        ] {
            assert!(classify(cmd).heavy, "{cmd}");
        }
        for cmd in [
            "git status",
            "Write-Output sldworks.exe",
            "Get-Process SLDWORKS",
            "Get-Content swn.py",
            "python ../swn.py quit C",
            "cat tools/godot_path.txt",
            "rg run_tests.ps1 README.md",
            "echo \"foo; godot.exe\"",
            "Get-Content game/project.godot",
            "cargo --version",
            "npm run testing-info",
            "rg pattern game/.godot/imported",
        ] {
            assert!(!classify(cmd).heavy, "{cmd}");
        }
    }

    #[test]
    fn rejects_recursion_and_reuses_slots() {
        let name = format!(r"Local\PwshPool.Test.{}", Uuid::new_v4());
        let first = try_slots(&name, 1, 1).unwrap().unwrap();
        assert!(try_slots(&name, 2, 1).unwrap().is_none());
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(try_slots(&name, 1, 1).unwrap().is_none());
                assert!(try_slots(&name, 2, 1).unwrap().is_some());
            });
        });
        drop(first);
        assert!(try_slots(&name, 1, 1).unwrap().is_some());
    }

    #[test]
    fn partial_reservation_releases_all_slots() {
        let name = format!(r"Local\PwshPool.Test.{}", Uuid::new_v4());
        let first = try_slots(&name, 2, 1).unwrap().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(try_slots(&name, 2, 2).unwrap().is_none());
                assert!(try_slots(&name, 2, 1).unwrap().is_some());
            });
        });
        drop(first);
        let both = try_slots(&name, 2, 2).unwrap().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| assert!(try_slots(&name, 2, 1).unwrap().is_none()));
        });
        drop(both);
        assert!(try_slots(&name, 2, 2).unwrap().is_some());
    }

    #[test]
    fn charges_both_commit_and_physical_headroom() {
        let slots = |physical, commit, request| {
            Memory {
                physical,
                commit,
                request,
            }
            .slots(2)
        };
        assert_eq!(slots(3514, 123, 256), None);
        assert_eq!(slots(512, 8192, 1), None);
        assert_eq!(slots(4096, 2816, 1024), Some(1));
        assert_eq!(slots(4096, 2816, 1025), Some(2));
        assert_eq!(slots(4096, 2816, 2049), None);
        assert_eq!(slots(2560, 8192, 2048), Some(2));
        assert!(Memory::sample(1).is_ok());
    }

    #[test]
    fn recovers_an_abandoned_slot() {
        let name = format!(r"Local\PwshPool.Test.{}", Uuid::new_v4());
        // Keep the object alive after the owner thread exits without releasing
        // it, as when one server crashes while another has the same slot open.
        let handle = open_slot(&name, 0).unwrap();
        let _abandoned = thread::spawn(move || {
            // SAFETY: this thread owns the handle until the wait completes.
            let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
            assert_eq!(status, WAIT_OBJECT_0);
            handle
        })
        .join()
        .unwrap();
        assert!(try_slots(&name, 1, 1).unwrap().is_some());
    }
}
