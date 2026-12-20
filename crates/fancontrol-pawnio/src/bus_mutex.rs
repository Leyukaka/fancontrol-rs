//! Serialize ISA (Super I/O) and SMBus access within this process, and coordinate
//! with other monitoring tools (HWiNFO, LibreHardwareMonitor, ...) through the
//! well-known global named mutexes.

use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use windows_sys::Win32::Foundation::{FALSE, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

pub static ISA: BusMutex = BusMutex::new("Global\\Access_ISABUS.HTP.Method");
pub static SMBUS: BusMutex = BusMutex::new("Global\\Access_SMBUS.HTP.Method");

/// Process-lifetime named mutex handle.
struct NamedMutex(HANDLE);
// SAFETY: Windows mutex handles are usable from any thread in the process.
unsafe impl Send for NamedMutex {}
unsafe impl Sync for NamedMutex {}

pub struct BusMutex {
    name: &'static str,
    process: Mutex<()>,
    named: OnceLock<Option<NamedMutex>>,
}

impl BusMutex {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            process: Mutex::new(()),
            named: OnceLock::new(),
        }
    }

    fn handle(&self) -> Option<HANDLE> {
        self.named
            .get_or_init(|| {
                let wide: Vec<u16> = self.name.encode_utf16().chain(Some(0)).collect();
                // SAFETY: null security attributes, valid NUL-terminated name. Opens
                // the existing object when another tool already created it.
                let handle = unsafe { CreateMutexW(std::ptr::null(), FALSE, wide.as_ptr()) };
                if handle.is_null() {
                    // SAFETY: plain thread-local error query.
                    let err = unsafe { GetLastError() };
                    tracing::debug!(err, name = self.name, "CreateMutex failed (non-fatal)");
                    return None;
                }
                Some(NamedMutex(handle))
            })
            .as_ref()
            .map(|h| h.0)
    }

    /// Best effort: always returns, even when another tool keeps the named mutex
    /// past `timeout` (reads, and the BIOS hand-back on exit).
    pub fn acquire(&'static self, timeout: Duration) -> BusGuard {
        let process = self.process.lock().unwrap_or_else(|e| e.into_inner());
        let held = self.handle().is_some_and(|handle| {
            let ms = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;
            // SAFETY: process-lifetime handle from CreateMutexW.
            let r = unsafe { WaitForSingleObject(handle, ms) };
            r == WAIT_OBJECT_0 || r == WAIT_ABANDONED
        });
        if !held {
            tracing::trace!(name = self.name, "named bus mutex not held, proceeding");
        }
        BusGuard {
            bus: self,
            held,
            _process: process,
        }
    }

    /// For PWM writes: fails instead of proceeding when another tool still holds
    /// the named mutex, so a write never lands in the middle of that tool's
    /// index/data sequence. The next curve step retries. Proceeds when the named
    /// mutex could not be created at all (nobody else can hold it then).
    pub fn acquire_for_write(&'static self, timeout: Duration) -> Result<BusGuard, String> {
        let guard = self.acquire(timeout);
        if !guard.held && self.handle().is_some() {
            return Err("ISA bus busy (held by another monitoring tool), write skipped".into());
        }
        Ok(guard)
    }
}

pub struct BusGuard {
    bus: &'static BusMutex,
    held: bool,
    /// Released after the named mutex (fields drop after `Drop::drop`).
    _process: MutexGuard<'static, ()>,
}

impl Drop for BusGuard {
    fn drop(&mut self) {
        if self.held
            && let Some(h) = self.bus.handle()
        {
            // SAFETY: this thread owns the mutex (`held`); the guard is not `Send`.
            unsafe { ReleaseMutex(h) };
        }
    }
}
