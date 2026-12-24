//! Windows input injection (`SendInput`) for remote mouse and keyboard control.

use super::proto::RemoteInputEvent;

#[cfg(windows)]
pub fn inject_input(ev: &RemoteInputEvent) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
        MOUSEINPUT, VIRTUAL_KEY,
    };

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
            let mut flags = KEYEVENTF_SCANCODE;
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
                        wVk: if scan == 0 {
                            VIRTUAL_KEY(vk)
                        } else {
                            VIRTUAL_KEY(0)
                        },
                        wScan: scan,
                        dwFlags: if scan == 0 {
                            if down {
                                Default::default()
                            } else {
                                KEYEVENTF_KEYUP
                            }
                        } else {
                            flags
                        },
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

#[cfg(not(windows))]
pub fn inject_input(_ev: &RemoteInputEvent) {}
