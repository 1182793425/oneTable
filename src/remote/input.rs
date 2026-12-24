//! Windows input injection (`SendInput`) for remote mouse and keyboard control,
//! with exact hardware scancode/VK handling and a zero-false-positive `WH_MOUSE_LL`
//! physical-mouse override detector (3-second host mouse priority).

use super::proto::RemoteInputEvent;

#[cfg(windows)]
mod win_input {
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            OnceLock,
        },
        thread,
        time::Instant,
    };

    use windows::Win32::{
        Foundation::{LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{
                SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
                VIRTUAL_KEY,
            },
            WindowsAndMessaging::{
                CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW,
                TranslateMessage, UnhookWindowsHookEx, HHOOK, MSG, MSLLHOOKSTRUCT, WH_MOUSE_LL,
                WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
            },
        },
    };

    use super::RemoteInputEvent;

    const LOCAL_MOUSE_OVERRIDE_MS: u64 = 3000;
    /// Signature tag placed in `dwExtraInfo` on all remotely-injected inputs so `WH_MOUSE_LL`
    /// distinguishes our own `SendInput` from real physical host mouse events with 100% accuracy!
    const OT_INJECT_MAGIC: usize = 0x4F54_494E;
    const LLMHF_INJECTED: u32 = 0x0000_0001;

    static EPOCH: OnceLock<Instant> = OnceLock::new();
    /// Monotonic ms timestamp until which all remote control input is blocked (host physical mouse priority).
    static OVERRIDE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
    static HOOK_STARTED: AtomicBool = AtomicBool::new(false);

    #[inline]
    fn now_ms() -> u64 {
        EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    unsafe extern "system" fn ll_mouse_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            let msg = wparam.0 as u32;
            if matches!(
                msg,
                WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL
            ) {
                let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                // ONLY real physical mouse hardware events (NOT injected by SendInput / oneTable)
                // trigger the 3-second local priority override -> ZERO self-lockout / recursion!
                let is_injected =
                    (ms.flags & LLMHF_INJECTED) != 0 || ms.dwExtraInfo == OT_INJECT_MAGIC;
                if !is_injected {
                    OVERRIDE_UNTIL_MS.store(now_ms() + LOCAL_MOUSE_OVERRIDE_MS, Ordering::Relaxed);
                }
            }
        }
        CallNextHookEx(HHOOK::default(), code, wparam, lparam)
    }

    /// Starts the lightweight background `WH_MOUSE_LL` monitor once per process when hosting.
    pub fn ensure_local_mouse_monitor() {
        if HOOK_STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        thread::spawn(|| unsafe {
            let Ok(hinst) = GetModuleHandleW(None) else {
                HOOK_STARTED.store(false, Ordering::SeqCst);
                return;
            };
            let Ok(hook) = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), hinst, 0) else {
                HOOK_STARTED.store(false, Ordering::SeqCst);
                return;
            };
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(hook);
            HOOK_STARTED.store(false, Ordering::SeqCst);
        });
    }

    #[inline]
    pub fn is_local_mouse_overriding() -> bool {
        now_ms() < OVERRIDE_UNTIL_MS.load(Ordering::Relaxed)
    }

    pub fn inject_input(ev: &RemoteInputEvent) {
        if is_local_mouse_overriding() {
            return;
        }

        let input = match *ev {
            RemoteInputEvent::MouseMoveAbs { x_norm, y_norm } => {
                let dx = (x_norm.clamp(0.0, 1.0) * 65535.0).round() as i32;
                let dy = (y_norm.clamp(0.0, 1.0) * 65535.0).round() as i32;
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                            time: 0,
                            dwExtraInfo: OT_INJECT_MAGIC,
                        },
                    },
                }
            }
            RemoteInputEvent::MouseButton { button, down } => {
                let flags = match (button, down) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_RIGHTDOWN,
                    (1, false) => MOUSEEVENTF_RIGHTUP,
                    (2, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (2, false) => MOUSEEVENTF_MIDDLEUP,
                    _ => return,
                };
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: 0,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: OT_INJECT_MAGIC,
                        },
                    },
                }
            }
            RemoteInputEvent::MouseWheel { delta_y, delta_x } => {
                let (flags, data) = if delta_y != 0 {
                    (MOUSEEVENTF_WHEEL, delta_y as i32 as u32)
                } else if delta_x != 0 {
                    (MOUSEEVENTF_HWHEEL, delta_x as i32 as u32)
                } else {
                    return;
                };
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: data,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: OT_INJECT_MAGIC,
                        },
                    },
                }
            }
            RemoteInputEvent::Key {
                vk,
                scan,
                extended,
                down,
            } => {
                let use_vk = scan == 0 || matches!(vk, 0x13 | 0x2C | 0x5B | 0x5C | 0x90);
                let mut flags = if use_vk {
                    Default::default()
                } else {
                    KEYEVENTF_SCANCODE
                };
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: if use_vk {
                                VIRTUAL_KEY(vk)
                            } else {
                                VIRTUAL_KEY(0)
                            },
                            wScan: if use_vk { 0 } else { scan },
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: OT_INJECT_MAGIC,
                        },
                    },
                }
            }
        };

        unsafe {
            let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(windows)]
pub use win_input::{ensure_local_mouse_monitor, inject_input};

#[cfg(not(windows))]
pub fn inject_input(_ev: &RemoteInputEvent) {}

#[cfg(not(windows))]
pub fn ensure_local_mouse_monitor() {}
