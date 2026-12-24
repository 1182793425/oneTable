//! Native Windows system tray icon, right-click menu, and Shell_NotifyIconW notification bridge.
//!
//! Uses direct Win32 `ShowWindow` / `SetForegroundWindow` / `PostMessageW(WM_CLOSE)` on the
//! main `eframe` window `HWND` so restoring from tray and exiting from the tray context menu
//! work instantaneously even while the main window is hidden.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, Receiver},
    Arc,
};

use eframe::egui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ShowWindow,
    Exit,
}

/// Generates a crisp 32x32 RGBA icon (blue rounded square with a clean white table glyph)
/// shared by both the window/taskbar icon and the system tray icon.
pub fn app_icon_rgba() -> (Vec<u8>, u32, u32) {
    let w = 32u32;
    let h = 32u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];

    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let dx = if x < 6 {
                6.0 - x as f32
            } else if x >= w - 6 {
                x as f32 - (w - 7) as f32
            } else {
                0.0
            };
            let dy = if y < 6 {
                6.0 - y as f32
            } else if y >= h - 6 {
                y as f32 - (h - 7) as f32
            } else {
                0.0
            };
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > 6.5 {
                continue;
            }

            let (mut r, mut g, mut b) = (37u8, 99u8, 235u8);
            let is_top_bar = (6..26).contains(&x) && (9..13).contains(&y);
            let is_left_leg = (9..13).contains(&x) && (13..24).contains(&y);
            let is_right_leg = (19..23).contains(&x) && (13..24).contains(&y);
            if is_top_bar || is_left_leg || is_right_leg {
                r = 255;
                g = 255;
                b = 255;
            }

            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    (rgba, w, h)
}

#[derive(Clone)]
pub struct TrayHandle {
    #[cfg(windows)]
    tray_hwnd: usize,
    #[cfg(windows)]
    main_hwnd: Arc<AtomicUsize>,
    exit_requested: Arc<AtomicBool>,
}

impl TrayHandle {
    /// Captures and stores the main `oneTable` Win32 window handle if not already captured.
    pub fn capture_main_window(&self) {
        #[cfg(windows)]
        {
            if self.main_hwnd.load(Ordering::Relaxed) == 0 {
                let h = win_impl::find_own_main_window();
                if h != 0 {
                    self.main_hwnd.store(h, Ordering::SeqCst);
                }
            }
        }
    }

    pub fn hide_main_window(&self) {
        #[cfg(windows)]
        {
            self.capture_main_window();
            let h = self.main_hwnd.load(Ordering::SeqCst);
            if h != 0 {
                win_impl::hide_window(h);
            }
        }
    }

    pub fn restore_main_window(&self) {
        #[cfg(windows)]
        {
            let h = self.main_hwnd.load(Ordering::SeqCst);
            if h != 0 {
                win_impl::restore_window(h);
            }
        }
    }

    pub fn is_exit_requested(&self) -> bool {
        self.exit_requested.load(Ordering::SeqCst)
    }

    pub fn show_notification(&self, title: &str, body: &str) {
        #[cfg(windows)]
        {
            if self.tray_hwnd == 0 {
                return;
            }
            let payload = Box::new((title.to_string(), body.to_string()));
            let ptr = Box::into_raw(payload) as isize;
            unsafe {
                let ok = windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    self.tray_hwnd as _,
                    win_impl::WM_APP_NOTIFY,
                    0,
                    ptr,
                );
                if ok == 0 {
                    let _ = Box::from_raw(ptr as *mut (String, String));
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (title, body);
        }
    }

    pub fn shutdown(&self) {
        #[cfg(windows)]
        {
            if self.tray_hwnd == 0 {
                return;
            }
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    self.tray_hwnd as _,
                    win_impl::WM_APP_QUIT,
                    0,
                    0,
                );
            }
        }
    }
}

pub fn spawn_tray(ctx: egui::Context) -> (TrayHandle, Receiver<TrayEvent>) {
    let (evt_tx, evt_rx) = mpsc::channel();
    let exit_requested = Arc::new(AtomicBool::new(false));

    #[cfg(not(windows))]
    {
        let _ = (ctx, evt_tx);
        return (TrayHandle { exit_requested }, evt_rx);
    }

    #[cfg(windows)]
    {
        let main_hwnd = Arc::new(AtomicUsize::new(0));
        let main_hwnd_bg = Arc::clone(&main_hwnd);
        let exit_bg = Arc::clone(&exit_requested);
        let (ready_tx, ready_rx) = mpsc::channel::<usize>();
        std::thread::spawn(move || {
            win_impl::run_tray_thread(ctx, evt_tx, main_hwnd_bg, exit_bg, ready_tx);
        });
        let tray_hwnd = ready_rx.recv().unwrap_or(0);
        (
            TrayHandle {
                tray_hwnd,
                main_hwnd,
                exit_requested,
            },
            evt_rx,
        )
    }
}

#[cfg(windows)]
mod win_impl {
    use std::{
        mem::{size_of, zeroed},
        ptr::null,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc::Sender,
            Arc,
        },
    };

    use eframe::egui;
    use windows_sys::Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{CreateBitmap, DeleteObject},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentProcessId},
        UI::{
            Shell::{
                Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
                NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
                DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows,
                GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowTextW,
                GetWindowThreadProcessId, PostMessageW, PostQuitMessage, RegisterClassW,
                SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TrackPopupMenu,
                TranslateMessage, GWLP_USERDATA, HICON, ICONINFO, MF_SEPARATOR, MF_STRING, MSG,
                SW_HIDE, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY,
                TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
                WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
            },
        },
    };

    use super::{app_icon_rgba, TrayEvent};

    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    pub const WM_APP_NOTIFY: u32 = WM_APP + 2;
    pub const WM_APP_QUIT: u32 = WM_APP + 3;

    const TRAY_UID: u32 = 1;
    const MENU_SHOW: u32 = 1001;
    const MENU_EXIT: u32 = 1002;

    struct TrayState {
        ctx: egui::Context,
        tx: Sender<TrayEvent>,
        main_hwnd: Arc<AtomicUsize>,
        exit_requested: Arc<AtomicBool>,
        hicon: HICON,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn copy_wide(dst: &mut [u16], src: &str) {
        dst.fill(0);
        let max_chars = dst.len().saturating_sub(1);
        for (i, u) in src.encode_utf16().take(max_chars).enumerate() {
            dst[i] = u;
        }
    }

    struct EnumSearch {
        pid: u32,
        found: usize,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = &mut *(lparam as *mut EnumSearch);
        let mut wpid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut wpid);
        if wpid == search.pid {
            let mut title = [0u16; 64];
            let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            if len > 0 {
                let s = String::from_utf16_lossy(&title[..len as usize]);
                if s == "oneTable" {
                    search.found = hwnd as usize;
                    return 0; // stop enumeration
                }
            }
        }
        1
    }

    pub fn find_own_main_window() -> usize {
        unsafe {
            let mut search = EnumSearch {
                pid: GetCurrentProcessId(),
                found: 0,
            };
            EnumWindows(Some(enum_proc), &mut search as *mut EnumSearch as LPARAM);
            search.found
        }
    }

    pub fn hide_window(hwnd: usize) {
        unsafe {
            ShowWindow(hwnd as HWND, SW_HIDE);
        }
    }

    pub fn restore_window(hwnd: usize) {
        unsafe {
            ShowWindow(hwnd as HWND, SW_SHOW);
            ShowWindow(hwnd as HWND, SW_RESTORE);
            SetForegroundWindow(hwnd as HWND);
        }
    }

    unsafe fn create_tray_hicon() -> HICON {
        let (rgba, w, h) = app_icon_rgba();
        let mut bgra = Vec::with_capacity(rgba.len());
        for chunk in rgba.chunks_exact(4) {
            bgra.push(chunk[2]);
            bgra.push(chunk[1]);
            bgra.push(chunk[0]);
            bgra.push(chunk[3]);
        }
        let color_bmp = CreateBitmap(w as i32, h as i32, 1, 32, bgra.as_ptr() as *const _);
        let mask_bytes = vec![0u8; ((w * h) / 8) as usize];
        let mask_bmp = CreateBitmap(w as i32, h as i32, 1, 1, mask_bytes.as_ptr() as *const _);
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info);
        if color_bmp != 0 {
            DeleteObject(color_bmp);
        }
        if mask_bmp != 0 {
            DeleteObject(mask_bmp);
        }
        icon
    }

    unsafe fn trigger_show(state: &TrayState) {
        let mut h = state.main_hwnd.load(Ordering::SeqCst);
        if h == 0 {
            h = find_own_main_window();
            if h != 0 {
                state.main_hwnd.store(h, Ordering::SeqCst);
            }
        }
        if h != 0 {
            restore_window(h);
        }
        let _ = state.tx.send(TrayEvent::ShowWindow);
        state.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        state
            .ctx
            .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        state.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        state.ctx.request_repaint();
    }

    unsafe fn trigger_exit(tray_hwnd: HWND, state: &TrayState) {
        // 1. Immediately remove the tray icon from the Windows notification area so it NEVER lingers!
        let mut nid: NOTIFYICONDATAW = zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = tray_hwnd;
        nid.uID = TRAY_UID;
        Shell_NotifyIconW(NIM_DELETE, &nid);

        // 2. Signal app exit and wake the main winit/eframe window even when hidden in tray.
        state.exit_requested.store(true, Ordering::SeqCst);
        let _ = state.tx.send(TrayEvent::Exit);
        state.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        let mut h = state.main_hwnd.load(Ordering::SeqCst);
        if h == 0 {
            h = find_own_main_window();
            if h != 0 {
                state.main_hwnd.store(h, Ordering::SeqCst);
            }
        }
        if h != 0 {
            PostMessageW(h as HWND, WM_CLOSE, 0, 0);
        }
        state.ctx.request_repaint();
    }

    unsafe fn show_context_menu(hwnd: HWND, state: &TrayState) {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let show_txt = to_wide("显示主窗口");
        let exit_txt = to_wide("退出 oneTable");
        AppendMenuW(menu, MF_STRING, MENU_SHOW as usize, show_txt.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, exit_txt.as_ptr());

        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        ) as u32;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);

        if cmd == MENU_SHOW {
            trigger_show(state);
        } else if cmd == MENU_EXIT {
            trigger_exit(hwnd, state);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayState;

        match msg {
            WM_TRAY_CALLBACK => {
                let ev = (lparam & 0xffff) as u32;
                if !state_ptr.is_null() {
                    let state = &*state_ptr;
                    match ev {
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => {
                            trigger_show(state);
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            show_context_menu(hwnd, state);
                        }
                        _ => {}
                    }
                }
                return 0;
            }
            WM_APP_NOTIFY => {
                if lparam != 0 {
                    let boxed = Box::from_raw(lparam as *mut (String, String));
                    let (title, body) = *boxed;
                    let mut nid: NOTIFYICONDATAW = zeroed();
                    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = hwnd;
                    nid.uID = TRAY_UID;
                    nid.uFlags = NIF_INFO;
                    nid.dwInfoFlags = NIIF_INFO;
                    copy_wide(&mut nid.szInfoTitle, &title);
                    copy_wide(&mut nid.szInfo, &body);
                    Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
                return 0;
            }
            WM_APP_QUIT => {
                let mut nid: NOTIFYICONDATAW = zeroed();
                nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = TRAY_UID;
                Shell_NotifyIconW(NIM_DELETE, &nid);
                DestroyWindow(hwnd);
                PostQuitMessage(0);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run_tray_thread(
        ctx: egui::Context,
        tx: Sender<TrayEvent>,
        main_hwnd: Arc<AtomicUsize>,
        exit_requested: Arc<AtomicBool>,
        ready_tx: Sender<usize>,
    ) {
        unsafe {
            let hinst = GetModuleHandleW(null());
            let class_name = to_wide("oneTable_TrayWindow_Class");
            let mut wc: WNDCLASSW = zeroed();
            wc.lpfnWndProc = Some(wnd_proc);
            wc.hInstance = hinst;
            wc.lpszClassName = class_name.as_ptr();
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                hinst,
                null(),
            );
            if hwnd == 0 {
                let _ = ready_tx.send(0);
                return;
            }

            let hicon = create_tray_hicon();
            let state = Box::new(TrayState {
                ctx,
                tx,
                main_hwnd,
                exit_requested,
                hicon,
            });
            let state_ptr = Box::into_raw(state);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = hicon;
            copy_wide(&mut nid.szTip, "oneTable");
            Shell_NotifyIconW(NIM_ADD, &nid);

            let _ = ready_tx.send(hwnd as usize);

            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let state = Box::from_raw(state_ptr);
            if state.hicon != 0 {
                DestroyIcon(state.hicon);
            }
        }
    }
}
