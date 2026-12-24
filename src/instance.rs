//! Single-instance guard on Windows using a named Mutex + named wake-up Event.
//!
//! When a second copy of `oneTable` is launched, it signals the wake-up event so the
//! already-running instance restores and focuses its window from the system tray, then exits.

#[cfg(windows)]
use std::ptr::null_mut;

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE},
    System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject,
        EVENT_MODIFY_STATE, INFINITE,
    },
};

#[cfg(windows)]
const MUTEX_NAME: &str = "Local\\oneTable_SingleInstance_Mutex";
#[cfg(windows)]
const WAKE_EVENT_NAME: &str = "Local\\oneTable_ShowWindow_Event";

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct SingleInstanceGuard {
    #[cfg(windows)]
    mutex: HANDLE,
    #[cfg(windows)]
    wake_event: HANDLE,
}

#[cfg(windows)]
unsafe impl Send for SingleInstanceGuard {}

impl SingleInstanceGuard {
    /// Tries to acquire the single-instance lock.
    /// Returns `None` if another instance is already running (after waking it up).
    pub fn acquire() -> Option<Self> {
        #[cfg(not(windows))]
        {
            Some(Self {})
        }

        #[cfg(windows)]
        unsafe {
            let m_name = to_wide(MUTEX_NAME);
            let mutex = CreateMutexW(null_mut(), 0, m_name.as_ptr());
            if mutex == 0 {
                // Fail open if OS refuses mutex creation.
                return Some(Self {
                    mutex: 0,
                    wake_event: 0,
                });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let e_name = to_wide(WAKE_EVENT_NAME);
                let ev = OpenEventW(EVENT_MODIFY_STATE, 0, e_name.as_ptr());
                if ev != 0 {
                    SetEvent(ev);
                    CloseHandle(ev);
                }
                CloseHandle(mutex);
                return None;
            }
            let e_name = to_wide(WAKE_EVENT_NAME);
            let wake_event = CreateEventW(null_mut(), 0, 0, e_name.as_ptr());
            Some(Self { mutex, wake_event })
        }
    }

    /// Spawns a lightweight background thread that invokes `on_wake` whenever a second
    /// instance attempts to launch.
    pub fn spawn_wake_listener<F>(&self, on_wake: F)
    where
        F: Fn() + Send + 'static,
    {
        #[cfg(not(windows))]
        {
            let _ = on_wake;
        }

        #[cfg(windows)]
        {
            if self.wake_event == 0 {
                return;
            }
            let raw_handle = self.wake_event as usize;
            std::thread::spawn(move || unsafe {
                let h = raw_handle as HANDLE;
                loop {
                    let rc = WaitForSingleObject(h, INFINITE);
                    if rc != 0 {
                        break;
                    }
                    on_wake();
                }
            });
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if self.wake_event != 0 {
                CloseHandle(self.wake_event);
                self.wake_event = 0;
            }
            if self.mutex != 0 {
                CloseHandle(self.mutex);
                self.mutex = 0;
            }
        }
    }
}
