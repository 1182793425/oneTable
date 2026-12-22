//! Hybrid low-latency desktop capture:
//! - Primary: Direct3D 11 DXGI Desktop Duplication (`< 1 ms` GPU capture, skips static frames)
//! - Fallback: Persistent Windows GDI `BitBlt`

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

use crate::remote::dxgi::{DxgiCapture, DxgiFrame};
use crate::remote::RemoteConfig;

pub enum CaptureOutcome<'a> {
    Frame(&'a [u8]),
    Unchanged,
    Failed,
}

pub enum BgraOutcome<'a> {
    Frame { data: &'a [u8], width: u32, height: u32 },
    Unchanged,
    Failed,
}

#[cfg(windows)]
pub struct CaptureSession {
    dxgi: Option<DxgiCapture>,
    dxgi_retry_countdown: u32,
    width: i32,
    height: i32,
    hdc_screen: *mut core::ffi::c_void,
    hdc_mem: *mut core::ffi::c_void,
    hbm: *mut core::ffi::c_void,
    old_obj: *mut core::ffi::c_void,
    bgra: Vec<u8>,
    rgb: Vec<u8>,
    jpeg: Vec<u8>,
}

#[cfg(windows)]
impl CaptureSession {
    pub fn new() -> Option<Self> {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, GetDC, ReleaseDC, SelectObject,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

        let dxgi = DxgiCapture::new();

        unsafe {
            let width = GetSystemMetrics(SM_CXSCREEN);
            let height = GetSystemMetrics(SM_CYSCREEN);
            if width <= 0 || height <= 0 {
                return None;
            }
            let hdc_screen = GetDC(std::ptr::null_mut());
            if hdc_screen.is_null() {
                return None;
            }
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_null() {
                ReleaseDC(std::ptr::null_mut(), hdc_screen);
                return None;
            }
            let hbm = CreateCompatibleBitmap(hdc_screen, width, height);
            if hbm.is_null() {
                DeleteDC(hdc_mem);
                ReleaseDC(std::ptr::null_mut(), hdc_screen);
                return None;
            }
            let old_obj = SelectObject(hdc_mem, hbm);
            let bgra = vec![0u8; (width * height * 4) as usize];
            let rgb = Vec::with_capacity((width * height * 3) as usize);
            let jpeg = Vec::with_capacity(256 * 1024);

            Some(Self {
                dxgi,
                dxgi_retry_countdown: 0,
                width,
                height,
                hdc_screen,
                hdc_mem,
                hbm,
                old_obj,
                bgra,
                rgb,
                jpeg,
            })
        }
    }

    pub fn backend_label(&self) -> &'static str {
        if self.dxgi.is_some() {
            "DXGI"
        } else {
            "GDI"
        }
    }

    pub fn current_dimensions(&self) -> (u32, u32) {
        if let Some(ref d) = self.dxgi {
            (d.width, d.height)
        } else {
            (self.width.max(2) as u32, self.height.max(2) as u32)
        }
    }

    /// Acquires the latest desktop BGRA framebuffer (DXGI preferred, GDI fallback)
    /// without CPU JPEG encoding — feeds straight into the hardware H.265/AV1 encoder pipe.
    pub fn capture_bgra(&mut self) -> BgraOutcome<'_> {
        let (src_w, src_h, use_dxgi_buf) = if let Some(ref mut dxgi) = self.dxgi {
            match dxgi.acquire_frame(16) {
                DxgiFrame::NewFrame => (dxgi.width, dxgi.height, true),
                DxgiFrame::Unchanged => return BgraOutcome::Unchanged,
                DxgiFrame::Lost => {
                    self.dxgi = None;
                    self.dxgi_retry_countdown = 120;
                    match self.capture_gdi() {
                        Some((w, h)) => (w as u32, h as u32, false),
                        None => return BgraOutcome::Failed,
                    }
                }
            }
        } else {
            if self.dxgi_retry_countdown > 0 {
                self.dxgi_retry_countdown -= 1;
            } else if let Some(d) = DxgiCapture::new() {
                self.dxgi = Some(d);
            } else {
                self.dxgi_retry_countdown = 180;
            }
            match self.capture_gdi() {
                Some((w, h)) => (w as u32, h as u32, false),
                None => return BgraOutcome::Failed,
            }
        };

        let data: &[u8] = if use_dxgi_buf {
            &self.dxgi.as_ref().unwrap().bgra
        } else {
            &self.bgra
        };
        BgraOutcome::Frame {
            data,
            width: src_w,
            height: src_h,
        }
    }

    fn capture_gdi(&mut self) -> Option<(usize, usize)> {
        use windows_sys::Win32::Graphics::Gdi::{
            BitBlt, GetDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

        unsafe {
            let cur_w = GetSystemMetrics(SM_CXSCREEN);
            let cur_h = GetSystemMetrics(SM_CYSCREEN);
            if cur_w != self.width || cur_h != self.height {
                if let Some(next) = Self::new() {
                    *self = next;
                } else {
                    return None;
                }
            }

            let w = self.width;
            let h = self.height;
            if BitBlt(self.hdc_mem, 0, 0, w, h, self.hdc_screen, 0, 0, SRCCOPY) == 0 {
                return None;
            }

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed()],
            };

            let lines = GetDIBits(
                self.hdc_mem,
                self.hbm,
                0,
                h as u32,
                self.bgra.as_mut_ptr() as *mut _,
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                return None;
            }
            Some((w as usize, h as usize))
        }
    }

    /// Captures the latest frame via DXGI Desktop Duplication (preferred) or GDI fallback,
    /// then downscales & encodes to JPEG into the reusable buffer.
    pub fn capture_jpeg(
        &mut self,
        cfg: RemoteConfig,
        quality_override: Option<u8>,
    ) -> CaptureOutcome<'_> {
        let (src_w, src_h, use_dxgi_buf) = if let Some(ref mut dxgi) = self.dxgi {
            match dxgi.acquire_frame(16) {
                DxgiFrame::NewFrame => (dxgi.width as usize, dxgi.height as usize, true),
                DxgiFrame::Unchanged => return CaptureOutcome::Unchanged,
                DxgiFrame::Lost => {
                    self.dxgi = None;
                    self.dxgi_retry_countdown = 120;
                    match self.capture_gdi() {
                        Some((w, h)) => (w, h, false),
                        None => return CaptureOutcome::Failed,
                    }
                }
            }
        } else {
            if self.dxgi_retry_countdown > 0 {
                self.dxgi_retry_countdown -= 1;
            } else if let Some(d) = DxgiCapture::new() {
                self.dxgi = Some(d);
            } else {
                self.dxgi_retry_countdown = 180;
            }
            match self.capture_gdi() {
                Some((w, h)) => (w, h, false),
                None => return CaptureOutcome::Failed,
            }
        };

        let bgra: &[u8] = if use_dxgi_buf {
            &self.dxgi.as_ref().unwrap().bgra
        } else {
            &self.bgra
        };

        let (dst_w, dst_h) = match cfg.resolution.max_height() {
            Some(max_h) if (src_h as u32) > max_h => {
                let dh = max_h as usize;
                let dw = ((src_w as f32) * (dh as f32 / src_h as f32)).round() as usize;
                ((dw & !1).max(2), (dh & !1).max(2))
            }
            _ => (src_w, src_h),
        };

        self.rgb.clear();
        self.rgb.reserve(dst_w * dst_h * 3);
        let rgb = &mut self.rgb;

        if dst_w == src_w && dst_h == src_h {
            for px in bgra.chunks_exact(4) {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
            }
        } else {
            let x_map: Vec<usize> = (0..dst_w).map(|x| ((x * src_w) / dst_w) * 4).collect();
            let stride = src_w * 4;
            for y in 0..dst_h {
                let sy = (y * src_h) / dst_h;
                let row = &bgra[sy * stride..(sy + 1) * stride];
                for &ox in &x_map {
                    rgb.push(row[ox + 2]);
                    rgb.push(row[ox + 1]);
                    rgb.push(row[ox]);
                }
            }
        }

        let quality = quality_override
            .unwrap_or_else(|| cfg.jpeg_quality())
            .clamp(25, 95);
        self.jpeg.clear();
        let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut self.jpeg), quality);
        if encoder
            .encode(rgb, dst_w as u32, dst_h as u32, ExtendedColorType::Rgb8)
            .is_err()
        {
            return CaptureOutcome::Failed;
        }
        CaptureOutcome::Frame(&self.jpeg)
    }
}

#[cfg(windows)]
impl Drop for CaptureSession {
    fn drop(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, ReleaseDC, SelectObject};
        unsafe {
            SelectObject(self.hdc_mem, self.old_obj);
            DeleteObject(self.hbm);
            DeleteDC(self.hdc_mem);
            ReleaseDC(std::ptr::null_mut(), self.hdc_screen);
        }
    }
}

#[cfg(not(windows))]
pub struct CaptureSession;

#[cfg(not(windows))]
impl CaptureSession {
    pub fn new() -> Option<Self> {
        None
    }
    pub fn backend_label(&self) -> &'static str {
        "N/A"
    }
    pub fn current_dimensions(&self) -> (u32, u32) {
        (1920, 1080)
    }
    pub fn capture_bgra(&mut self) -> BgraOutcome<'_> {
        BgraOutcome::Failed
    }
    pub fn capture_jpeg(
        &mut self,
        _cfg: RemoteConfig,
        _quality_override: Option<u8>,
    ) -> CaptureOutcome<'_> {
        CaptureOutcome::Failed
    }
}
