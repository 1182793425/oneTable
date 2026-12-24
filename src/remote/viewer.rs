//! Dedicated native Win32 + DX11 SwapChain viewer window for zero-copy remote desktop rendering.
//!
//! Bypasses `egui::TextureHandle` completely:
//! - MFT hardware decoder outputs GPU `ID3D11Texture2D` (NV12)
//! - `ID3D11VideoProcessor` blits NV12 -> SwapChain BackBuffer (BGRA) purely inside VRAM
//! - `Present(0, DXGI_PRESENT_ALLOW_TEARING)` minimizes display latency
//! - Supports `F11` / `Alt+Enter` borderless fullscreen, raw mouse/keyboard capture, and local
//!   hardware cursor rendering (`CreateIconIndirect` + `SetCursor`).

use std::sync::mpsc::Sender;

use super::{
    overlay::StrokeSeg,
    proto::{RemoteInputEvent, VideoCodec},
};

pub enum ViewerCmd {
    /// Compressed Annex B frame ready for MFT hardware decoding + immediate GPU presentation.
    VideoFrame {
        codec: VideoCodec,
        data: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// Update hardware cursor bitmap shape (BGRA 32bpp).
    CursorShape {
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        bgra: Vec<u8>,
    },
    /// Enable/disable sending mouse & keyboard control events to the host.
    SetControlEnabled(bool),
    /// Enable/disable collaborative pen drawing mode on the viewer window.
    SetPenMode {
        enabled: bool,
        color: [u8; 3],
        ttl_ms: u32,
    },
    /// Render a fading stroke received from the host / another viewer.
    AddStroke(StrokeSeg),
    /// Update window title with live FPS / RTT / bitrate stats.
    UpdateTitle(String),
    /// Toggle borderless fullscreen mode.
    ToggleFullscreen,
    /// Close the viewer window cleanly.
    Close,
}

#[derive(Clone)]
pub struct ViewerHandle {
    pub cmd_tx: Sender<ViewerCmd>,
}

impl ViewerHandle {
    pub fn send(&self, cmd: ViewerCmd) {
        let _ = self.cmd_tx.send(cmd);
    }
}

pub fn spawn_viewer_window(
    title: String,
    width: u32,
    height: u32,
    on_input: impl Fn(RemoteInputEvent) + Send + 'static,
    on_stroke: impl Fn(StrokeSeg) + Send + 'static,
    on_closed: impl Fn() + Send + 'static,
) -> ViewerHandle {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();

    #[cfg(windows)]
    {
        std::thread::spawn(move || {
            win_view::run_viewer_thread(
                title, width, height, cmd_rx, on_input, on_stroke, on_closed,
            );
        });
    }
    #[cfg(not(windows))]
    {
        let _ = (title, width, height, cmd_rx, on_input, on_stroke, on_closed);
    }

    ViewerHandle { cmd_tx }
}

#[cfg(windows)]
mod win_view {
    use std::{
        mem::zeroed,
        sync::mpsc::Receiver,
    };

    use windows::{
        core::{Interface, PCWSTR},
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::{
                Direct3D::{
                    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                },
                Direct3D11::{
                    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
                    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
                    ID3D11VideoProcessorOutputView, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
                    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
                },
                Dxgi::{
                    Common::{
                        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL,
                        DXGI_SAMPLE_DESC,
                    },
                    IDXGIDevice, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1,
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING,
                    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    DXGI_USAGE_RENDER_TARGET_OUTPUT,
                },
                Gdi::{
                    ClientToScreen, CreateBitmap, DeleteObject, GetMonitorInfoW, MonitorFromWindow,
                    MONITORINFO, MONITOR_DEFAULTTONEAREST,
                },
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                Input::KeyboardAndMouse::{VK_F11, VK_RETURN},
                WindowsAndMessaging::{
                    CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyIcon,
                    DestroyWindow, DispatchMessageW, GetClientRect, GetWindowLongPtrW,
                    GetWindowPlacement, PeekMessageW, RegisterClassW, SetCursor,
                    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, SetWindowTextW,
                    ShowWindow, TranslateMessage, CW_USEDEFAULT, GWLP_USERDATA, GWL_STYLE,
                    HCURSOR, HICON, HWND_TOP, ICONINFO, MSG, PM_REMOVE, SWP_FRAMECHANGED,
                    SWP_NOOWNERZORDER, SWP_NOZORDER, SW_SHOW, WINDOWPLACEMENT, WM_CLOSE,
                    WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
                    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
                    WM_MOVE, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WM_SYSKEYDOWN,
                    WM_SYSKEYUP, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
                },
            },
        },
    };

    use crate::{
        logger,
        remote::{
            decoder::MftHardwareDecoder,
            overlay::{spawn_rect_overlay, OverlayHandle, StrokeSeg},
            proto::RemoteInputEvent,
        },
    };

    use super::ViewerCmd;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WindowCallbacks {
        on_input: Box<dyn Fn(RemoteInputEvent)>,
        on_stroke: Box<dyn Fn(StrokeSeg)>,
        overlay: OverlayHandle,
        control_enabled: bool,
        pen_enabled: bool,
        pen_drawing: bool,
        pen_last: Option<(f32, f32)>,
        pen_color: [u8; 3],
        pen_ttl_ms: u32,
        closed: bool,
        resized: Option<(u32, u32)>,
        moved_or_sized: bool,
        toggle_fullscreen: bool,
        custom_cursor: Option<HICON>,
    }

    struct Dx11Renderer {
        device: ID3D11Device,
        _context: ID3D11DeviceContext,
        swap_chain: IDXGISwapChain1,
        allow_tearing: bool,
        video_device: ID3D11VideoDevice,
        video_ctx: ID3D11VideoContext,
        vp_enum: Option<ID3D11VideoProcessorEnumerator>,
        processor: Option<ID3D11VideoProcessor>,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    }

    impl Dx11Renderer {
        unsafe fn new(hwnd: HWND, init_w: u32, init_h: u32) -> Result<Self, String> {
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("Viewer D3D11CreateDevice 失败：{e}"))?;
            let device = device.ok_or_else(|| "Viewer D3D11Device 为空".to_string())?;
            let context = context.ok_or_else(|| "Viewer D3D11Context 为空".to_string())?;

            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let dxgi_dev: IDXGIDevice = device.cast().map_err(|e| format!("IDXGIDevice 失败：{e}"))?;
            let adapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| format!("GetAdapter 失败：{e}"))?;
            let factory: IDXGIFactory2 = adapter
                .GetParent()
                .map_err(|e| format!("GetParent(IDXGIFactory2) 失败：{e}"))?;

            let mut allow_tearing = false;
            if let Ok(f5) = factory.cast::<IDXGIFactory5>() {
                let mut val: u32 = 0;
                if f5
                    .CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut val as *mut _ as *mut _,
                        std::mem::size_of::<u32>() as u32,
                    )
                    .is_ok()
                {
                    allow_tearing = val != 0;
                }
            }

            let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: init_w.max(320),
                Height: init_h.max(180),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: if allow_tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                },
            };

            let swap_chain = factory
                .CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None)
                .map_err(|e| format!("CreateSwapChainForHwnd 失败：{e}"))?;

            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| format!("Viewer ID3D11VideoDevice 失败：{e}"))?;
            let video_ctx: ID3D11VideoContext = context
                .cast()
                .map_err(|e| format!("Viewer ID3D11VideoContext 失败：{e}"))?;

            Ok(Self {
                device,
                _context: context,
                swap_chain,
                allow_tearing,
                video_device,
                video_ctx,
                vp_enum: None,
                processor: None,
                src_w: 0,
                src_h: 0,
                dst_w: init_w.max(320),
                dst_h: init_h.max(180),
            })
        }

        unsafe fn resize(&mut self, w: u32, h: u32) {
            let w = w.max(64);
            let h = h.max(64);
            if w == self.dst_w && h == self.dst_h {
                return;
            }
            let flags = if self.allow_tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
            } else {
                DXGI_SWAP_CHAIN_FLAG(0)
            };
            if self
                .swap_chain
                .ResizeBuffers(0, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, flags)
                .is_ok()
            {
                self.dst_w = w;
                self.dst_h = h;
                self.processor = None;
                self.vp_enum = None;
            }
        }

        unsafe fn ensure_processor(&mut self, src_w: u32, src_h: u32) -> Result<(), String> {
            if self.processor.is_some() && self.src_w == src_w && self.src_h == src_h {
                return Ok(());
            }
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: src_w.max(16),
                InputHeight: src_h.max(16),
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: self.dst_w.max(16),
                OutputHeight: self.dst_h.max(16),
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let vp_enum = self
                .video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(|e| format!("Viewer CreateVideoProcessorEnumerator 失败：{e}"))?;
            let processor = self
                .video_device
                .CreateVideoProcessor(&vp_enum, 0)
                .map_err(|e| format!("Viewer CreateVideoProcessor 失败：{e}"))?;
            self.vp_enum = Some(vp_enum);
            self.processor = Some(processor);
            self.src_w = src_w;
            self.src_h = src_h;
            Ok(())
        }

        unsafe fn present_nv12(
            &mut self,
            tex: &ID3D11Texture2D,
            subresource: u32,
            src_w: u32,
            src_h: u32,
        ) {
            if self.ensure_processor(src_w, src_h).is_err() {
                return;
            }
            let (Some(vp_enum), Some(processor)) = (&self.vp_enum, &self.processor) else {
                return;
            };
            let Ok(back_buf) = self.swap_chain.GetBuffer::<ID3D11Texture2D>(0) else {
                return;
            };

            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subresource,
                    },
                },
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            if self
                .video_device
                .CreateVideoProcessorInputView(tex, vp_enum, &iv_desc, Some(&mut in_view))
                .is_err()
            {
                return;
            }
            let Some(in_view) = in_view else { return };

            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
            if self
                .video_device
                .CreateVideoProcessorOutputView(&back_buf, vp_enum, &ov_desc, Some(&mut out_view))
                .is_err()
            {
                return;
            }
            let Some(out_view) = out_view else { return };

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: self.dst_w as i32,
                bottom: self.dst_h as i32,
            };
            self.video_ctx
                .VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&src_rect));
            self.video_ctx
                .VideoProcessorSetStreamDestRect(processor, 0, true, Some(&dst_rect));
            self.video_ctx
                .VideoProcessorSetOutputTargetRect(processor, true, Some(&dst_rect));

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ..Default::default()
            }];
            let _ = self.video_ctx.VideoProcessorBlt(processor, &out_view, 0, &streams);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);

            let present_flags = if self.allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            let _ = self.swap_chain.Present(0, present_flags);
        }
    }

    unsafe fn create_cursor_from_bgra(
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        bgra: &[u8],
    ) -> Option<HICON> {
        if width == 0 || height == 0 || bgra.len() < (width * height * 4) as usize {
            return None;
        }
        let color_bmp = CreateBitmap(width as i32, height as i32, 1, 32, Some(bgra.as_ptr() as _));
        let mask_bytes = vec![0u8; ((width * height + 7) / 8) as usize];
        let mask_bmp = CreateBitmap(
            width as i32,
            height as i32,
            1,
            1,
            Some(mask_bytes.as_ptr() as _),
        );
        let info = ICONINFO {
            fIcon: false.into(),
            xHotspot: hot_x,
            yHotspot: hot_y,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        icon
    }

    unsafe extern "system" fn viewer_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let cb_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowCallbacks;
        if !cb_ptr.is_null() {
            let cb = &mut *cb_ptr;
            match msg {
                WM_CLOSE => {
                    cb.closed = true;
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    cb.closed = true;
                    return LRESULT(0);
                }
                WM_SIZE => {
                    let w = (lparam.0 & 0xffff) as u32;
                    let h = ((lparam.0 >> 16) & 0xffff) as u32;
                    if w > 0 && h > 0 {
                        cb.resized = Some((w, h));
                    }
                    cb.moved_or_sized = true;
                    return LRESULT(0);
                }
                WM_MOVE => {
                    cb.moved_or_sized = true;
                    return LRESULT(0);
                }
                WM_SETCURSOR => {
                    if (lparam.0 & 0xffff) == 1 && !cb.pen_enabled {
                        if let Some(cur) = cb.custom_cursor {
                            SetCursor(HCURSOR(cur.0));
                            return LRESULT(1);
                        }
                    }
                }
                WM_MOUSEMOVE => {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let cw = (rc.right - rc.left).max(1) as f32;
                    let ch = (rc.bottom - rc.top).max(1) as f32;
                    let x = (lparam.0 & 0xffff) as i16 as f32;
                    let y = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
                    let nx = (x / cw).clamp(0.0, 1.0);
                    let ny = (y / ch).clamp(0.0, 1.0);
                    if cb.pen_enabled {
                        if cb.pen_drawing {
                            if let Some((lx, ly)) = cb.pen_last {
                                let seg = StrokeSeg {
                                    x0: lx,
                                    y0: ly,
                                    x1: nx,
                                    y1: ny,
                                    color: cb.pen_color,
                                    width: 3.0,
                                    ttl_ms: cb.pen_ttl_ms,
                                };
                                cb.overlay.add_stroke(seg.clone());
                                (cb.on_stroke)(seg);
                            }
                            cb.pen_last = Some((nx, ny));
                        }
                    } else if cb.control_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseMoveAbs {
                            x_norm: nx,
                            y_norm: ny,
                        });
                    }
                    return LRESULT(0);
                }
                WM_LBUTTONDOWN => {
                    if cb.pen_enabled {
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let cw = (rc.right - rc.left).max(1) as f32;
                        let ch = (rc.bottom - rc.top).max(1) as f32;
                        let x = (lparam.0 & 0xffff) as i16 as f32;
                        let y = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
                        cb.pen_drawing = true;
                        cb.pen_last = Some(((x / cw).clamp(0.0, 1.0), (y / ch).clamp(0.0, 1.0)));
                    } else if cb.control_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseButton {
                            button: 0,
                            down: true,
                        });
                    }
                    return LRESULT(0);
                }
                WM_LBUTTONUP => {
                    if cb.pen_enabled {
                        cb.pen_drawing = false;
                        cb.pen_last = None;
                    } else if cb.control_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseButton {
                            button: 0,
                            down: false,
                        });
                    }
                    return LRESULT(0);
                }
                WM_RBUTTONDOWN => {
                    if cb.control_enabled && !cb.pen_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseButton {
                            button: 1,
                            down: true,
                        });
                    }
                    return LRESULT(0);
                }
                WM_RBUTTONUP => {
                    if cb.control_enabled && !cb.pen_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseButton {
                            button: 1,
                            down: false,
                        });
                    }
                    return LRESULT(0);
                }
                WM_MBUTTONDOWN => {
                    if cb.control_enabled && !cb.pen_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseButton {
                            button: 2,
                            down: true,
                        });
                    }
                    return LRESULT(0);
                }
                WM_MBUTTONUP => {
                    if cb.control_enabled && !cb.pen_enabled {
                        (cb.on_input)(RemoteInputEvent::MouseButton {
                            button: 2,
                            down: false,
                        });
                    }
                    return LRESULT(0);
                }
                WM_MOUSEWHEEL => {
                    if cb.control_enabled && !cb.pen_enabled {
                        let delta = ((wparam.0 >> 16) & 0xffff) as i16;
                        (cb.on_input)(RemoteInputEvent::MouseWheel {
                            delta_y: delta,
                            delta_x: 0,
                        });
                    }
                    return LRESULT(0);
                }
                WM_MOUSEHWHEEL => {
                    if cb.control_enabled && !cb.pen_enabled {
                        let delta = ((wparam.0 >> 16) & 0xffff) as i16;
                        (cb.on_input)(RemoteInputEvent::MouseWheel {
                            delta_y: 0,
                            delta_x: delta,
                        });
                    }
                    return LRESULT(0);
                }
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let vk = (wparam.0 & 0xffff) as u16;
                    if vk == VK_F11.0 || (msg == WM_SYSKEYDOWN && vk == VK_RETURN.0) {
                        cb.toggle_fullscreen = true;
                        return LRESULT(0);
                    }
                    if cb.control_enabled && !cb.pen_enabled {
                        let scan = ((lparam.0 >> 16) & 0xff) as u16;
                        let extended = ((lparam.0 >> 24) & 1) != 0;
                        (cb.on_input)(RemoteInputEvent::Key {
                            vk,
                            scan,
                            extended,
                            down: true,
                        });
                    }
                    return LRESULT(0);
                }
                WM_KEYUP | WM_SYSKEYUP => {
                    let vk = (wparam.0 & 0xffff) as u16;
                    if vk == VK_F11.0 {
                        return LRESULT(0);
                    }
                    if cb.control_enabled && !cb.pen_enabled {
                        let scan = ((lparam.0 >> 16) & 0xff) as u16;
                        let extended = ((lparam.0 >> 24) & 1) != 0;
                        (cb.on_input)(RemoteInputEvent::Key {
                            vk,
                            scan,
                            extended,
                            down: false,
                        });
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe fn client_screen_rect(hwnd: HWND) -> (i32, i32, i32, i32) {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let mut pt = POINT { x: rc.left, y: rc.top };
        let _ = ClientToScreen(hwnd, &mut pt);
        (pt.x, pt.y, (rc.right - rc.left).max(16), (rc.bottom - rc.top).max(16))
    }

    pub fn run_viewer_thread(
        title: String,
        init_w: u32,
        init_h: u32,
        cmd_rx: Receiver<ViewerCmd>,
        on_input: impl Fn(RemoteInputEvent) + Send + 'static,
        on_stroke: impl Fn(StrokeSeg) + Send + 'static,
        on_closed: impl Fn() + Send + 'static,
    ) {
        unsafe {
            let Ok(hinst) = GetModuleHandleW(None) else {
                on_closed();
                return;
            };
            let class_name = to_wide("oneTable_RemoteViewer_Class");
            let mut wc: WNDCLASSW = zeroed();
            wc.lpfnWndProc = Some(viewer_wnd_proc);
            wc.hInstance = hinst.into();
            wc.lpszClassName = PCWSTR(class_name.as_ptr());
            RegisterClassW(&wc);

            let win_w = init_w.clamp(640, 1280) as i32;
            let win_h = init_h.clamp(360, 720) as i32;
            let title_w = to_wide(&title);

            let Ok(hwnd) = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                win_w,
                win_h,
                None,
                None,
                hinst,
                None,
            ) else {
                on_closed();
                return;
            };

            let _ = ShowWindow(hwnd, SW_SHOW);
            let (ox, oy, ow, oh) = client_screen_rect(hwnd);
            let overlay = spawn_rect_overlay(ox, oy, ow, oh);

            let mut callbacks = Box::new(WindowCallbacks {
                on_input: Box::new(on_input),
                on_stroke: Box::new(on_stroke),
                overlay: overlay.clone(),
                control_enabled: false,
                pen_enabled: false,
                pen_drawing: false,
                pen_last: None,
                pen_color: [239, 68, 68], // bright red default
                pen_ttl_ms: 3000,
                closed: false,
                resized: None,
                moved_or_sized: false,
                toggle_fullscreen: false,
                custom_cursor: None,
            });
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&mut *callbacks as *mut WindowCallbacks) as isize,
            );

            let mut renderer = match Dx11Renderer::new(hwnd, win_w as u32, win_h as u32) {
                Ok(r) => r,
                Err(e) => {
                    logger::error("remote", format!("启动 DX11 渲染器失败：{e}"));
                    let _ = DestroyWindow(hwnd);
                    on_closed();
                    return;
                }
            };

            let mut decoder: Option<MftHardwareDecoder> = None;
            let mut is_fullscreen = false;
            let mut saved_placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };

            let mut msg = MSG::default();
            while !callbacks.closed {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if let Some((rw, rh)) = callbacks.resized.take() {
                    renderer.resize(rw, rh);
                }

                if callbacks.toggle_fullscreen {
                    callbacks.toggle_fullscreen = false;
                    toggle_borderless_fullscreen(hwnd, &mut is_fullscreen, &mut saved_placement);
                    callbacks.moved_or_sized = true;
                }

                if callbacks.moved_or_sized {
                    callbacks.moved_or_sized = false;
                    let (nx, ny, nw, nh) = client_screen_rect(hwnd);
                    overlay.set_rect(nx, ny, nw, nh);
                }

                let mut got_work = false;
                while let Ok(cmd) = cmd_rx.try_recv() {
                    got_work = true;
                    match cmd {
                        ViewerCmd::VideoFrame {
                            codec,
                            data,
                            width,
                            height,
                        } => {
                            let need_new = decoder
                                .as_ref()
                                .map(|d| d.codec != codec)
                                .unwrap_or(true);
                            if need_new {
                                match MftHardwareDecoder::new(
                                    &renderer.device,
                                    codec,
                                    width,
                                    height,
                                ) {
                                    Ok(d) => decoder = Some(d),
                                    Err(e) => {
                                        logger::error("remote", format!("创建硬解码器失败：{e}"));
                                        continue;
                                    }
                                }
                            }
                            if let Some(ref mut dec) = decoder {
                                if let Ok(frames) = dec.decode_frame(&data) {
                                    for f in frames {
                                        renderer.present_nv12(
                                            &f.texture,
                                            f.subresource_idx,
                                            f.width,
                                            f.height,
                                        );
                                    }
                                }
                            }
                        }
                        ViewerCmd::CursorShape {
                            width,
                            height,
                            hot_x,
                            hot_y,
                            bgra,
                        } => {
                            if let Some(new_icon) =
                                create_cursor_from_bgra(width, height, hot_x, hot_y, &bgra)
                            {
                                if let Some(old) = callbacks.custom_cursor.replace(new_icon) {
                                    let _ = DestroyIcon(old);
                                }
                                SetCursor(HCURSOR(new_icon.0));
                            }
                        }
                        ViewerCmd::SetControlEnabled(en) => {
                            callbacks.control_enabled = en;
                        }
                        ViewerCmd::SetPenMode {
                            enabled,
                            color,
                            ttl_ms,
                        } => {
                            callbacks.pen_enabled = enabled;
                            callbacks.pen_color = color;
                            callbacks.pen_ttl_ms = ttl_ms;
                            if !enabled {
                                callbacks.pen_drawing = false;
                                callbacks.pen_last = None;
                            }
                        }
                        ViewerCmd::AddStroke(seg) => {
                            overlay.add_stroke(seg);
                        }
                        ViewerCmd::UpdateTitle(t) => {
                            let tw = to_wide(&t);
                            let _ = SetWindowTextW(hwnd, PCWSTR(tw.as_ptr()));
                        }
                        ViewerCmd::ToggleFullscreen => {
                            toggle_borderless_fullscreen(
                                hwnd,
                                &mut is_fullscreen,
                                &mut saved_placement,
                            );
                        }
                        ViewerCmd::Close => {
                            callbacks.closed = true;
                            let _ = DestroyWindow(hwnd);
                            break;
                        }
                    }
                }

                if !got_work {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }

            overlay.close();
            if let Some(cur) = callbacks.custom_cursor.take() {
                let _ = DestroyIcon(cur);
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            on_closed();
        }
    }

    unsafe fn toggle_borderless_fullscreen(
        hwnd: HWND,
        is_fullscreen: &mut bool,
        saved: &mut WINDOWPLACEMENT,
    ) {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if !*is_fullscreen {
            let _ = GetWindowPlacement(hwnd, saved);
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !WS_OVERLAPPEDWINDOW.0) as isize);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    mi.rcMonitor.left,
                    mi.rcMonitor.top,
                    mi.rcMonitor.right - mi.rcMonitor.left,
                    mi.rcMonitor.bottom - mi.rcMonitor.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
                *is_fullscreen = true;
            }
        } else {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (style | WS_OVERLAPPEDWINDOW.0) as isize);
            let _ = SetWindowPlacement(hwnd, saved);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
            *is_fullscreen = false;
        }
    }
}
