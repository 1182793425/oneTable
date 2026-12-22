//! High-speed persistent Windows GDI screen capture + single-pass downscale + JPEG encoder.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

use crate::remote::RemoteConfig;

#[cfg(windows)]
pub struct CaptureSession {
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

    /// Captures the primary desktop into an encoded JPEG buffer with an optional quality override.
    /// Reuses all GDI handles and pixel buffers across frames.
    pub fn capture_jpeg(&mut self, cfg: RemoteConfig, quality_override: Option<u8>) -> Option<&[u8]> {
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
                    biHeight: -h, // top-down DIB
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
        }

        let src_w = self.width as usize;
        let src_h = self.height as usize;
        let (dst_w, dst_h) = match cfg.resolution.max_height() {
            Some(max_h) if (src_h as u32) > max_h => {
                let dh = max_h as usize;
                let dw = ((src_w as f32) * (dh as f32 / src_h as f32)).round() as usize;
                ((dw & !1).max(2), (dh & !1).max(2))
            }
            _ => (src_w, src_h),
        };

        // Single-pass BGRA -> RGB conversion with fast integer coordinate mapping when scaling.
        self.rgb.clear();
        self.rgb.reserve(dst_w * dst_h * 3);
        let bgra = &self.bgra;
        let rgb = &mut self.rgb;

        if dst_w == src_w && dst_h == src_h {
            for px in bgra.chunks_exact(4) {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
            }
        } else {
            // Precompute X source byte offsets once per frame (zero floating point in inner loop).
            let x_map: Vec<usize> = (0..dst_w)
                .map(|x| ((x * src_w) / dst_w) * 4)
                .collect();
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

        let quality = quality_override.unwrap_or_else(|| cfg.jpeg_quality()).clamp(25, 95);
        self.jpeg.clear();
        let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut self.jpeg), quality);
        encoder
            .encode(rgb, dst_w as u32, dst_h as u32, ExtendedColorType::Rgb8)
            .ok()?;
        Some(&self.jpeg)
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
    pub fn capture_jpeg(&mut self, _cfg: RemoteConfig, _quality_override: Option<u8>) -> Option<&[u8]> {
        None
    }
}
