//! Transparent click-through fading annotation overlay (telestrator) for both:
//! - Host desktop (covers primary monitor so host sees everyone's fading strokes while working)
//! - Viewer window (tracks the DX11 viewer client rect so all viewers see everyone's strokes)
//!
//! Uses a native Win32 `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`
//! window with `UpdateLayeredWindow` (premultiplied 32bpp ARGB DIB). Sleeps at 0% CPU when no
//! strokes are active and smoothly fades strokes out over their configured `ttl_ms`.

use std::sync::mpsc::{self, Sender};

#[derive(Debug, Clone)]
pub struct StrokeSeg {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub color: [u8; 3],
    pub width: f32,
    pub ttl_ms: u32,
}

pub enum OverlayCmd {
    AddStroke(StrokeSeg),
    /// Updates overlay screen rectangle `(left, top, width, height)` (used when tracking a viewer HWND).
    SetRect(i32, i32, i32, i32),
    Clear,
    Close,
}

#[derive(Clone)]
pub struct OverlayHandle {
    tx: Sender<OverlayCmd>,
}

impl OverlayHandle {
    pub fn add_stroke(&self, seg: StrokeSeg) {
        let _ = self.tx.send(OverlayCmd::AddStroke(seg));
    }

    pub fn set_rect(&self, x: i32, y: i32, w: i32, h: i32) {
        let _ = self.tx.send(OverlayCmd::SetRect(x, y, w, h));
    }

    pub fn clear(&self) {
        let _ = self.tx.send(OverlayCmd::Clear);
    }

    pub fn close(&self) {
        let _ = self.tx.send(OverlayCmd::Close);
    }
}

/// Spawns a click-through transparent annotation overlay covering the primary monitor (for host).
/// Sets `WDA_EXCLUDEFROMCAPTURE` so the host sees all fading strokes on their physical monitor
/// while DXGI Desktop Duplication captures a 100% clean desktop without double strokes!
pub fn spawn_host_overlay() -> OverlayHandle {
    let (tx, rx) = mpsc::channel();
    #[cfg(windows)]
    {
        std::thread::spawn(move || win_ov::run_overlay_thread(None, true, rx));
    }
    #[cfg(not(windows))]
    {
        let _ = rx;
    }
    OverlayHandle { tx }
}

/// Spawns a click-through transparent annotation overlay synced to a viewer window's client rect.
pub fn spawn_rect_overlay(x: i32, y: i32, w: i32, h: i32) -> OverlayHandle {
    let (tx, rx) = mpsc::channel();
    #[cfg(windows)]
    {
        std::thread::spawn(move || win_ov::run_overlay_thread(Some((x, y, w, h)), false, rx));
    }
    #[cfg(not(windows))]
    {
        let _ = (x, y, w, h, rx);
    }
    OverlayHandle { tx }
}

#[cfg(windows)]
mod win_ov {
    use std::{
        ffi::c_void,
        mem::zeroed,
        sync::mpsc::Receiver,
        time::{Duration, Instant},
    };

    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
            Graphics::Gdi::{
                CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject,
                AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
                DIB_RGB_COLORS, HBITMAP, HDC,
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
                PeekMessageW, RegisterClassW, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
                UpdateLayeredWindow, HWND_TOPMOST, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN,
                SWP_NOACTIVATE, SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WNDCLASSW,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    };

    use super::{OverlayCmd, StrokeSeg};

    struct ActiveStroke {
        seg: StrokeSeg,
        created: Instant,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct DibSurface {
        hdc: HDC,
        hbmp: HBITMAP,
        bits: *mut u8,
        w: i32,
        h: i32,
    }

    impl DibSurface {
        unsafe fn new(w: i32, h: i32) -> Option<Self> {
            let w = w.max(16);
            let h = h.max(16);
            let hdc = CreateCompatibleDC(None);
            if hdc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(hdc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(hdc);
                return None;
            }
            SelectObject(hdc, hbmp);
            Some(Self {
                hdc,
                hbmp,
                bits: bits as *mut u8,
                w,
                h,
            })
        }

        unsafe fn clear(&mut self) {
            let len = (self.w * self.h * 4) as usize;
            std::ptr::write_bytes(self.bits, 0, len);
        }

        /// Draws a laser-pointer / neon-glow fading segment into the premultiplied BGRA DIB:
        /// soft colored outer bloom halo + crisp colored body + bright white-hot inner core
        /// so temporary annotations read clearly on both dark and light screens.
        unsafe fn draw_segment(
            &mut self,
            x0: f32,
            y0: f32,
            x1: f32,
            y1: f32,
            color: [u8; 3],
            radius: f32,
            alpha: f32,
        ) {
            let w = self.w;
            let h = self.h;
            let r = radius.clamp(1.0, 20.0);
            let outer_r = (r * 2.2).max(r + 2.5);
            let min_x = (x0.min(x1) - outer_r - 1.5).floor().max(0.0) as i32;
            let max_x = (x0.max(x1) + outer_r + 1.5).ceil().min((w - 1) as f32) as i32;
            let min_y = (y0.min(y1) - outer_r - 1.5).floor().max(0.0) as i32;
            let max_y = (y0.max(y1) + outer_r + 1.5).ceil().min((h - 1) as f32) as i32;

            let dx = x1 - x0;
            let dy = y1 - y0;
            let len_sq = dx * dx + dy * dy;

            let slice = std::slice::from_raw_parts_mut(self.bits, (w * h * 4) as usize);

            for py in min_y..=max_y {
                let fy = py as f32 + 0.5;
                for px in min_x..=max_x {
                    let fx = px as f32 + 0.5;
                    let t = if len_sq > 1e-4 {
                        (((fx - x0) * dx + (fy - y0) * dy) / len_sq).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let cx = x0 + t * dx;
                    let cy = y0 + t * dy;
                    let dist = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                    if dist > outer_r {
                        continue;
                    }

                    // 3-layer laser glow profile: white-hot core -> vivid color -> soft outer halo
                    let (src_a, r_col, g_col, b_col) = if dist <= r * 0.45 {
                        // Luminous white-tinted core
                        let mix = 0.72f32;
                        (
                            alpha,
                            color[0] as f32 * (1.0 - mix) + 255.0 * mix,
                            color[1] as f32 * (1.0 - mix) + 255.0 * mix,
                            color[2] as f32 * (1.0 - mix) + 255.0 * mix,
                        )
                    } else if dist <= r {
                        // Vivid colored stroke body
                        (alpha * 0.92, color[0] as f32, color[1] as f32, color[2] as f32)
                    } else {
                        // Soft neon bloom falloff
                        let halo_t = (1.0 - (dist - r) / (outer_r - r)).clamp(0.0, 1.0);
                        let halo_a = halo_t * halo_t * 0.48 * alpha;
                        (halo_a, color[0] as f32, color[1] as f32, color[2] as f32)
                    };

                    if src_a <= 0.004 {
                        continue;
                    }

                    let idx = ((py * w + px) * 4) as usize;
                    let inv = 1.0 - src_a;
                    let sb = b_col * src_a;
                    let sg = g_col * src_a;
                    let sr = r_col * src_a;
                    let sa = 255.0 * src_a;

                    slice[idx] = (sb + slice[idx] as f32 * inv).min(255.0) as u8;
                    slice[idx + 1] = (sg + slice[idx + 1] as f32 * inv).min(255.0) as u8;
                    slice[idx + 2] = (sr + slice[idx + 2] as f32 * inv).min(255.0) as u8;
                    slice[idx + 3] = (sa + slice[idx + 3] as f32 * inv).min(255.0) as u8;
                }
            }
        }
    }

    impl Drop for DibSurface {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteObject(self.hbmp);
                let _ = DeleteDC(self.hdc);
            }
        }
    }

    unsafe extern "system" fn overlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run_overlay_thread(
        initial_rect: Option<(i32, i32, i32, i32)>,
        exclude_from_capture: bool,
        rx: Receiver<OverlayCmd>,
    ) {
        unsafe {
            let Ok(hinst) = GetModuleHandleW(None) else {
                return;
            };
            let class_name = to_wide("oneTable_AnnotationOverlay_Class");
            let mut wc: WNDCLASSW = zeroed();
            wc.lpfnWndProc = Some(overlay_wnd_proc);
            wc.hInstance = hinst.into();
            wc.lpszClassName = PCWSTR(class_name.as_ptr());
            RegisterClassW(&wc);

            let (mut ox, mut oy, mut ow, mut oh) = initial_rect.unwrap_or_else(|| {
                (
                    0,
                    0,
                    GetSystemMetrics(SM_CXSCREEN).max(640),
                    GetSystemMetrics(SM_CYSCREEN).max(360),
                )
            });

            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_POPUP,
                ox,
                oy,
                ow,
                oh,
                None,
                None,
                hinst,
                None,
            ) else {
                return;
            };

            if exclude_from_capture {
                // Exclude host's annotation overlay from DXGI Desktop Duplication at DWM level
                // so viewers never see duplicate baked-in strokes in the video stream!
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let mut dib = match DibSurface::new(ow, oh) {
                Some(d) => d,
                None => {
                    let _ = DestroyWindow(hwnd);
                    return;
                }
            };

            let mut strokes: Vec<ActiveStroke> = Vec::new();
            let mut was_non_empty = false;
            let mut msg = MSG::default();

            loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = DispatchMessageW(&msg);
                }

                let mut rect_changed = false;
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        OverlayCmd::AddStroke(seg) => {
                            strokes.push(ActiveStroke {
                                seg,
                                created: Instant::now(),
                            });
                            if strokes.len() > 2000 {
                                let drop_n = strokes.len() - 2000;
                                strokes.drain(0..drop_n);
                            }
                        }
                        OverlayCmd::SetRect(x, y, w, h) => {
                            let w = w.max(16);
                            let h = h.max(16);
                            if (x, y, w, h) != (ox, oy, ow, oh) {
                                ox = x;
                                oy = y;
                                ow = w;
                                oh = h;
                                rect_changed = true;
                            }
                        }
                        OverlayCmd::Clear => {
                            strokes.clear();
                        }
                        OverlayCmd::Close => {
                            let _ = DestroyWindow(hwnd);
                            return;
                        }
                    }
                }

                if rect_changed {
                    let _ = SetWindowPos(hwnd, HWND_TOPMOST, ox, oy, ow, oh, SWP_NOACTIVATE);
                    if let Some(new_dib) = DibSurface::new(ow, oh) {
                        dib = new_dib;
                    }
                }

                let now = Instant::now();
                strokes.retain(|s| {
                    let ttl = Duration::from_millis(s.seg.ttl_ms.clamp(500, 15_000) as u64);
                    now.duration_since(s.created) < ttl
                });

                let need_present = !strokes.is_empty() || was_non_empty || rect_changed;
                if need_present {
                    dib.clear();
                    for s in &strokes {
                        let ttl_s = (s.seg.ttl_ms.clamp(500, 15_000) as f32) / 1000.0;
                        let age_s = now.duration_since(s.created).as_secs_f32();
                        let frac = (age_s / ttl_s).clamp(0.0, 1.0);
                        // Hold full opacity for first 55%, then smoothly fade out to 0.
                        let alpha = if frac < 0.55 {
                            1.0
                        } else {
                            ((1.0 - frac) / 0.45).clamp(0.0, 1.0)
                        };
                        dib.draw_segment(
                            s.seg.x0 * ow as f32,
                            s.seg.y0 * oh as f32,
                            s.seg.x1 * ow as f32,
                            s.seg.y1 * oh as f32,
                            s.seg.color,
                            s.seg.width,
                            alpha,
                        );
                    }

                    let pt_dst = POINT { x: ox, y: oy };
                    let sz = SIZE { cx: ow, cy: oh };
                    let pt_src = POINT { x: 0, y: 0 };
                    let blend = BLENDFUNCTION {
                        BlendOp: AC_SRC_OVER as u8,
                        BlendFlags: 0,
                        SourceConstantAlpha: 255,
                        AlphaFormat: AC_SRC_ALPHA as u8,
                    };
                    let _ = UpdateLayeredWindow(
                        hwnd,
                        None,
                        Some(&pt_dst),
                        Some(&sz),
                        dib.hdc,
                        Some(&pt_src),
                        COLORREF(0),
                        Some(&blend),
                        ULW_ALPHA,
                    );
                    was_non_empty = !strokes.is_empty();
                }

                // 60 FPS while fading strokes are visible; low-power idle when empty.
                let sleep_ms = if strokes.is_empty() { 30 } else { 16 };
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
        }
    }
}
