//! Zero-copy DXGI Desktop Duplication capture with `ACCESS_LOST` auto-rebuild,
//! anti-starvation sleep on `WAIT_TIMEOUT`, and decoupled hardware cursor extraction.
//!
//! Directly applies the battle-tested patterns from Sunshine's `display_base.cpp` & `display_vram.cpp`.

#[cfg(windows)]
pub use win_cap::*;

#[cfg(windows)]
mod win_cap {
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        thread,
        time::Duration,
    };

    use windows::{
        core::Interface,
        Win32::{
            Graphics::{
                Direct3D::{
                    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                },
                Direct3D11::{
                    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                },
                Dxgi::{
                    Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5,
                    IDXGIOutputDuplication, DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST,
                    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
                    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
                    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
                    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
                },
            },
            System::{
                Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED},
                StationsAndDesktops::{
                    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
                },
            },
        },
    };

    use crate::logger;

    #[derive(Debug, Clone)]
    pub struct CursorShapeUpdate {
        pub hash: u64,
        pub width: u32,
        pub height: u32,
        pub hot_x: u32,
        pub hot_y: u32,
        pub bgra: Vec<u8>,
    }

    #[derive(Debug, Clone, Copy)]
    pub struct CursorPosUpdate {
        pub x_norm: f32,
        pub y_norm: f32,
        pub visible: bool,
    }

    pub struct CapturedFrame {
        /// GPU-resident copy of the desktop frame (safe to keep after `ReleaseFrame()`).
        pub texture: ID3D11Texture2D,
        pub has_image_update: bool,
        pub cursor_pos: Option<CursorPosUpdate>,
        pub cursor_shape: Option<CursorShapeUpdate>,
    }

    pub struct DxgiCapturer {
        pub device: ID3D11Device,
        pub context: ID3D11DeviceContext,
        factory: IDXGIFactory1,
        adapter: IDXGIAdapter1,
        dup: Option<IDXGIOutputDuplication>,
        /// Persistent GPU-resident BGRA texture holding the latest desktop frame.
        staging_gpu: Option<ID3D11Texture2D>,
        pub width: u32,
        pub height: u32,
        last_cursor_hash: u64,
        shape_scratch: Vec<u8>,
    }

    impl DxgiCapturer {
        pub fn new() -> Result<Self, String> {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED);
                sync_thread_desktop();

                let factory: IDXGIFactory1 =
                    CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 失败：{e}"))?;

                let (adapter, width, height) = find_primary_adapter(&factory)?;

                let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                let mut device = None;
                let mut context = None;
                let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice 失败：{e}"))?;

                let device = device.ok_or_else(|| "D3D11Device 为空".to_string())?;
                let context = context.ok_or_else(|| "D3D11DeviceContext 为空".to_string())?;

                // Critical for Media Foundation IMFDXGIDeviceManager + async MFT safety.
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }

                let mut cap = Self {
                    device,
                    context,
                    factory,
                    adapter,
                    dup: None,
                    staging_gpu: None,
                    width,
                    height,
                    last_cursor_hash: 0,
                    shape_scratch: Vec::new(),
                };
                cap.init_duplication()?;
                Ok(cap)
            }
        }

        fn init_duplication(&mut self) -> Result<(), String> {
            unsafe {
                self.dup = None;
                sync_thread_desktop();

                if !self.factory.IsCurrent().as_bool() {
                    if let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() {
                        self.factory = f;
                        if let Ok((ad, w, h)) = find_primary_adapter(&self.factory) {
                            self.adapter = ad;
                            self.width = w;
                            self.height = h;
                        }
                    }
                }

                let output = self
                    .adapter
                    .EnumOutputs(0)
                    .map_err(|e| format!("EnumOutputs 失败：{e}"))?;

                let dup = if let Ok(out5) = output.cast::<IDXGIOutput5>() {
                    let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
                    let mut res = Err(windows::core::Error::from_win32());
                    for _ in 0..2 {
                        sync_thread_desktop();
                        res = out5.DuplicateOutput1(&self.device, 0, &formats);
                        if res.is_ok() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(120));
                    }
                    match res {
                        Ok(d) => d,
                        Err(_) => {
                            let out1: IDXGIOutput1 = output
                                .cast()
                                .map_err(|e| format!("Query IDXGIOutput1 失败：{e}"))?;
                            out1.DuplicateOutput(&self.device)
                                .map_err(|e| format!("DuplicateOutput 失败：{e}"))?
                        }
                    }
                } else {
                    let out1: IDXGIOutput1 = output
                        .cast()
                        .map_err(|e| format!("Query IDXGIOutput1 失败：{e}"))?;
                    out1.DuplicateOutput(&self.device)
                        .map_err(|e| format!("DuplicateOutput 失败：{e}"))?
                };

                let desc = dup.GetDesc();
                self.width = desc.ModeDesc.Width.max(1);
                self.height = desc.ModeDesc.Height.max(1);
                self.dup = Some(dup);
                self.ensure_staging_texture()?;
                logger::info(
                    "remote",
                    format!("DXGI 抓屏已初始化：{}x{}", self.width, self.height),
                );
                Ok(())
            }
        }

        fn ensure_staging_texture(&mut self) -> Result<(), String> {
            let need_new = match &self.staging_gpu {
                Some(t) => {
                    let mut d = D3D11_TEXTURE2D_DESC::default();
                    unsafe { t.GetDesc(&mut d) };
                    d.Width != self.width || d.Height != self.height
                }
                None => true,
            };
            if !need_new {
                return Ok(());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .map_err(|e| format!("创建抓屏显存纹理失败：{e}"))?;
            }
            self.staging_gpu = tex;
            Ok(())
        }

        /// Acquires the next desktop frame (zero CPU readback). Returns `Ok(None)` on timeout.
        pub fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, String> {
            unsafe {
                if !self.factory.IsCurrent().as_bool() || self.dup.is_none() {
                    self.init_duplication()?;
                }
                let Some(dup) = self.dup.clone() else {
                    return Ok(None);
                };

                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                let hr = dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource);

                match hr {
                    Ok(()) => {
                        let mut has_image_update = false;
                        if let Some(res) = resource {
                            if let Ok(src_tex) = res.cast::<ID3D11Texture2D>() {
                                if let Some(dst_tex) = &self.staging_gpu {
                                    // Pure GPU-to-GPU copy; keeps DesktopResource lock minimal.
                                    self.context.CopyResource(dst_tex, &src_tex);
                                    has_image_update =
                                        info.LastPresentTime != 0 || info.AccumulatedFrames > 0;
                                }
                            }
                        }

                        // Decoupled hardware cursor position & shape capture (like Sunshine).
                        let cursor_pos = if info.LastMouseUpdateTime != 0 {
                            Some(CursorPosUpdate {
                                x_norm: (info.PointerPosition.Position.x as f32
                                    / self.width.max(1) as f32)
                                    .clamp(0.0, 1.0),
                                y_norm: (info.PointerPosition.Position.y as f32
                                    / self.height.max(1) as f32)
                                    .clamp(0.0, 1.0),
                                visible: info.PointerPosition.Visible.as_bool(),
                            })
                        } else {
                            None
                        };

                        let cursor_shape = if info.PointerShapeBufferSize > 0 {
                            self.capture_cursor_shape(&dup, info.PointerShapeBufferSize as usize)
                        } else {
                            None
                        };

                        let rel = dup.ReleaseFrame();
                        if let Err(e) = rel {
                            if e.code() == DXGI_ERROR_ACCESS_LOST {
                                self.dup = None;
                            }
                        }

                        if let Some(tex) = self.staging_gpu.clone() {
                            return Ok(Some(CapturedFrame {
                                texture: tex,
                                has_image_update,
                                cursor_pos,
                                cursor_shape,
                            }));
                        }
                        Ok(None)
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        // Sunshine anti-starvation pattern: yield briefly without holding the
                        // unfair D3D11 device lock so the encoder thread is never starved on static screens.
                        thread::sleep(Duration::from_millis(10));
                        Ok(None)
                    }
                    Err(e)
                        if e.code() == DXGI_ERROR_ACCESS_LOST
                            || e.code() == DXGI_ERROR_ACCESS_DENIED =>
                    {
                        logger::warn("remote", "DXGI 桌面会话丢失（锁屏/UAC/切分辨率），正在重建…");
                        self.dup = None;
                        thread::sleep(Duration::from_millis(100));
                        let _ = self.init_duplication();
                        Ok(None)
                    }
                    Err(e) => Err(format!("AcquireNextFrame 失败：{e}")),
                }
            }
        }

        /// Returns the last captured GPU texture (useful when forcing an IDR on a static screen).
        pub fn last_texture(&self) -> Option<ID3D11Texture2D> {
            self.staging_gpu.clone()
        }

        unsafe fn capture_cursor_shape(
            &mut self,
            dup: &IDXGIOutputDuplication,
            buf_size: usize,
        ) -> Option<CursorShapeUpdate> {
            if buf_size == 0 || buf_size > 256 * 1024 {
                return None;
            }
            self.shape_scratch.resize(buf_size, 0);
            let mut required = 0u32;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            if dup
                .GetFramePointerShape(
                    buf_size as u32,
                    self.shape_scratch.as_mut_ptr() as *mut _,
                    &mut required,
                    &mut shape_info,
                )
                .is_err()
            {
                return None;
            }

            let raw = &self.shape_scratch[..required.min(buf_size as u32) as usize];
            let (w, h, bgra) = convert_cursor_to_bgra(raw, &shape_info)?;

            let mut hasher = DefaultHasher::new();
            w.hash(&mut hasher);
            h.hash(&mut hasher);
            shape_info.HotSpot.x.hash(&mut hasher);
            shape_info.HotSpot.y.hash(&mut hasher);
            bgra.hash(&mut hasher);
            let hash = hasher.finish();
            if hash == self.last_cursor_hash {
                return None;
            }
            self.last_cursor_hash = hash;

            Some(CursorShapeUpdate {
                hash,
                width: w,
                height: h,
                hot_x: shape_info.HotSpot.x.max(0) as u32,
                hot_y: shape_info.HotSpot.y.max(0) as u32,
                bgra,
            })
        }
    }

    impl Drop for DxgiCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }

    fn convert_cursor_to_bgra(
        raw: &[u8],
        info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let w = info.Width;
        if w == 0 || w > 128 {
            return None;
        }
        let kind = info.Type as i32;
        if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 {
            let h = info.Height;
            if h == 0 || h > 128 || raw.len() < (w * h * 4) as usize {
                return None;
            }
            return Some((w, h, raw[..(w * h * 4) as usize].to_vec()));
        }
        if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 {
            let h = info.Height;
            if h == 0 || h > 128 || raw.len() < (w * h * 4) as usize {
                return None;
            }
            let mut out = raw[..(w * h * 4) as usize].to_vec();
            for px in out.chunks_exact_mut(4) {
                if px[3] == 0x00 {
                    px[3] = 0xFF; // opaque color pixel
                } else {
                    // XOR pixel -> approximate visible inverted pixel with opaque alpha
                    px[0] = 255 - px[0];
                    px[1] = 255 - px[1];
                    px[2] = 255 - px[2];
                    px[3] = 0xFF;
                }
            }
            return Some((w, h, out));
        }
        if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
            let h = info.Height / 2;
            if h == 0 || h > 128 {
                return None;
            }
            let pitch = info.Pitch as usize;
            let mask_bytes = pitch * h as usize;
            if raw.len() < mask_bytes * 2 {
                return None;
            }
            let and_mask = &raw[..mask_bytes];
            let xor_mask = &raw[mask_bytes..mask_bytes * 2];
            let mut out = vec![0u8; (w * h * 4) as usize];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let byte_idx = y * pitch + (x / 8);
                    let bit = 1u8 << (7 - (x % 8));
                    let a = (and_mask[byte_idx] & bit) != 0;
                    let xr = (xor_mask[byte_idx] & bit) != 0;
                    let dst = (y * w as usize + x) * 4;
                    match (a, xr) {
                        (false, false) => out[dst..dst + 4].copy_from_slice(&[0, 0, 0, 255]),
                        (false, true) => out[dst..dst + 4].copy_from_slice(&[255, 255, 255, 255]),
                        (true, true) => out[dst..dst + 4].copy_from_slice(&[0, 0, 0, 255]),
                        (true, false) => {} // transparent
                    }
                }
            }
            return Some((w, h, out));
        }
        None
    }

    unsafe fn find_primary_adapter(
        factory: &IDXGIFactory1,
    ) -> Result<(IDXGIAdapter1, u32, u32), String> {
        let mut idx = 0u32;
        while let Ok(ad) = factory.EnumAdapters1(idx) {
            if let Ok(out) = ad.EnumOutputs(0) {
                if let Ok(desc) = out.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() {
                        let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left)
                            .max(1) as u32;
                        let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top)
                            .max(1) as u32;
                        return Ok((ad, w, h));
                    }
                }
            }
            idx += 1;
        }
        Err("未找到已连接到桌面的显示适配器".to_string())
    }

    unsafe fn sync_thread_desktop() {
        if let Ok(desk) =
            OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(0x0100))
        {
            let _ = SetThreadDesktop(desk);
            let _ = CloseDesktop(desk);
        }
    }
}
