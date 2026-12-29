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

// A scheduling hint, not a shell parser or an authorization decision.
pub fn heavy(command: &str) -> bool {
    static HEAVY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)(?:^|[\s'"\\/;&|])(?:"#,
            r"godot(?:[0-9_-][\w.-]*)?(?:\.exe)?|gut_cmdln\.gd|(?:run_tests|check_project)\.ps1",
            r"|(?:msbuild|rustc|ninja|blender|pytest|vitest|tsc|playwright)(?:\.exe|\.cmd)?",
            r#"|(?:cargo|go|dotnet)(?:\.exe)?['"]?\s+(?:build|test|check|clippy|publish)"#,
            r#"|(?:npm|pnpm|yarn|bun)(?:\.cmd|\.exe)?['"]?\s+(?:run\s+)?"#,
            r"(?:build|test|check|lint|ci|install)(?::[\w-]+)*",
            r#"|cmake(?:\.exe)?['"]?\s+--build|node(?:\.exe)?['"]?\s+--test"#,
            r#"|(?:python3?|py)(?:\.exe)?['"]?\s+-m\s+unittest"#,
            r#")(?:$|[\s'";&|])"#
        ))
        .unwrap()
    });
    HEAVY.is_match(command)
}

// Win32 mutexes allow recursive acquisition. Never let a worker take a second
// permit, including one from a different class, while it holds the first.
thread_local! {
    static HELD: Cell<bool> = const { Cell::new(false) };
}

#[must_use]
pub struct Permit {
    handle: OwnedHandle,
    // ReleaseMutex must run on the thread which acquired the mutex.
    _thread: PhantomData<Rc<()>>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        // SAFETY: the handle is live and only the owning thread can drop it.
        unsafe { ReleaseMutex(self.handle.as_raw_handle()) };
        HELD.set(false);
    }
}

pub fn try_acquire(heavy: bool) -> Result<Option<Permit>, String> {
    if heavy {
        try_slots(r"Global\PwshPool.Capacity.v1.heavy", 2)
    } else {
        try_slots(r"Global\PwshPool.Capacity.v1.light", 4)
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

fn try_slots(prefix: &str, limit: usize) -> Result<Option<Permit>, String> {
    if HELD.get() {
        return Ok(None);
    }
    for index in 0..limit {
        let handle = open_slot(prefix, index)?;
        // SAFETY: the handle stays open for the duration of this zero-time wait.
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
            // No mutable shared data to recover when an owner dies.
            WAIT_OBJECT_0 | WAIT_ABANDONED => {
                HELD.set(true);
                return Ok(Some(Permit {
                    handle,
                    _thread: PhantomData,
                }));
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
            r#""C:\Program Files\CMake\cmake.exe" --build out"#,
        ] {
            assert!(heavy(cmd), "{cmd}");
        }
        for cmd in [
            "git status",
            "Get-Content game/project.godot",
            "cargo --version",
            "npm run testing-info",
            "rg pattern game/.godot/imported",
        ] {
            assert!(!heavy(cmd), "{cmd}");
        }
    }

    #[test]
    fn rejects_recursion_and_reuses_slots() {
        let name = format!(r"Local\PwshPool.Test.{}", Uuid::new_v4());
        let first = try_slots(&name, 1).unwrap().unwrap();
        assert!(try_slots(&name, 2).unwrap().is_none());
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(try_slots(&name, 1).unwrap().is_none());
                assert!(try_slots(&name, 2).unwrap().is_some());
            });
        });
        drop(first);
        assert!(try_slots(&name, 1).unwrap().is_some());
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
        assert!(try_slots(&name, 1).unwrap().is_some());
    }
}
