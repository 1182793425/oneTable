//! Windows input injection (`SendInput`) for remote mouse and keyboard control,
//! with exact hardware scancode/VK handling and automatic 3-second local-mouse priority override.

use super::proto::RemoteInputEvent;

#[cfg(windows)]
mod win_input {
    use std::{
        sync::{
            atomic::{AtomicI64, AtomicU64, Ordering},
            OnceLock,
        },
        time::Instant,
    };

    use windows::Win32::{
        Foundation::POINT,
        UI::{
            Input::KeyboardAndMouse::{
                SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
                VIRTUAL_KEY,
            },
            WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN},
        },
    };

    use super::RemoteInputEvent;

    const LOCAL_MOUSE_OVERRIDE_MS: u64 = 3000;

    static EPOCH: OnceLock<Instant> = OnceLock::new();
    /// Packed `(x << 32) | (y & 0xffff_ffff)` of the last cursor pos we injected remotely.
    static LAST_INJECTED_XY: AtomicI64 = AtomicI64::new(i64::MIN);
    /// Packed `(x << 32) | (y & 0xffff_ffff)` of the last cursor pos observed by `GetCursorPos`.
    static LAST_OBSERVED_XY: AtomicI64 = AtomicI64::new(i64::MIN);
    /// Monotonic ms timestamp until which all remote control input is blocked (local mouse priority).
    static OVERRIDE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

    #[inline]
    fn now_ms() -> u64 {
        EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    #[inline]
    fn pack_xy(x: i32, y: i32) -> i64 {
        ((x as i64) << 32) | ((y as u32) as i64)
    }

    #[inline]
    fn unpack_xy(v: i64) -> (i32, i32) {
        ((v >> 32) as i32, (v as u32) as i32)
    }

    /// Detects physical local mouse movement on the host. If the host user moves their mouse,
    /// immediately blocks all incoming remote control input until the local mouse stays still for 3s.
    pub fn poll_local_mouse_activity() {
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() {
                return;
            }
        }
        let cur = pack_xy(pt.x, pt.y);
        let prev_obs = LAST_OBSERVED_XY.swap(cur, Ordering::Relaxed);
        if prev_obs == i64::MIN {
            return;
        }
        let (ox, oy) = unpack_xy(prev_obs);
        let moved_from_obs = (pt.x - ox).abs().max((pt.y - oy).abs());
        if moved_from_obs < 6 {
            return;
        }

        let inj = LAST_INJECTED_XY.load(Ordering::Relaxed);
        let from_injected = if inj == i64::MIN {
            i32::MAX
        } else {
            let (ix, iy) = unpack_xy(inj);
            (pt.x - ix).abs().max((pt.y - iy).abs())
        };

        // Cursor moved significantly away from our last remotely-injected position -> host touched mouse!
        if from_injected >= 12 {
            OVERRIDE_UNTIL_MS.store(now_ms() + LOCAL_MOUSE_OVERRIDE_MS, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn is_local_mouse_overriding() -> bool {
        now_ms() < OVERRIDE_UNTIL_MS.load(Ordering::Relaxed)
    }

    pub fn inject_input(ev: &RemoteInputEvent) {
        poll_local_mouse_activity();
        if is_local_mouse_overriding() {
            return;
        }

        let input = match *ev {
            RemoteInputEvent::MouseMoveAbs { x_norm, y_norm } => {
                let nx = x_norm.clamp(0.0, 1.0);
                let ny = y_norm.clamp(0.0, 1.0);
                unsafe {
                    let sw = GetSystemMetrics(SM_CXSCREEN).max(1) as f32;
                    let sh = GetSystemMetrics(SM_CYSCREEN).max(1) as f32;
                    let px = (nx * (sw - 1.0)).round() as i32;
                    let py = (ny * (sh - 1.0)).round() as i32;
                    let packed = pack_xy(px, py);
                    LAST_INJECTED_XY.store(packed, Ordering::Relaxed);
                    LAST_OBSERVED_XY.store(packed, Ordering::Relaxed);
                }
                let dx = (nx * 65535.0).round() as i32;
                let dy = (ny * 65535.0).round() as i32;
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                            time: 0,
                            dwExtraInfo: 0,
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
                            dwExtraInfo: 0,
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
                            dwExtraInfo: 0,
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
                // Special Windows system/toggle keys (Win, Pause, PrintScreen, NumLock) are much
                // more reliable via Virtual-Key injection; regular keys use hardware scancode so
                // IME / keyboard layout mismatches never happen!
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
                            dwExtraInfo: 0,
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
pub use win_input::{inject_input, poll_local_mouse_activity};

#[cfg(not(windows))]
pub fn inject_input(_ev: &RemoteInputEvent) {}

#[cfg(not(windows))]
pub fn poll_local_mouse_activity() {}
