//! Lightweight Windows GDI screen capture + resize + JPEG encoder.

use std::io::Cursor;

use image::{
    codecs::jpeg::JpegEncoder,
    imageops::{resize, FilterType},
    RgbImage,
};

use crate::remote::RemoteConfig;

#[cfg(windows)]
pub fn capture_screen_jpeg(cfg: RemoteConfig) -> Option<(Vec<u8>, u32, u32)> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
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
        let hbm = CreateCompatibleBitmap(hdc_screen, width, height);
        let old = SelectObject(hdc_mem, hbm);

        let blt_ok = BitBlt(hdc_mem, 0, 0, width, height, hdc_screen, 0, 0, SRCCOPY);
        if blt_ok == 0 {
            SelectObject(hdc_mem, old);
            DeleteObject(hbm);
            DeleteDC(hdc_mem);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            return None;
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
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

        let mut bgra = vec![0u8; (width * height * 4) as usize];
        let lines = GetDIBits(
            hdc_mem,
            hbm,
            0,
            height as u32,
            bgra.as_mut_ptr() as *mut _,
            &mut bmi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old);
        DeleteObject(hbm);
        DeleteDC(hdc_mem);
        ReleaseDC(std::ptr::null_mut(), hdc_screen);

        if lines == 0 {
            return None;
        }

        // Convert BGRA -> RGB tightly packed
        let w = width as u32;
        let h = height as u32;
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in bgra.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }

        let mut img = RgbImage::from_raw(w, h, rgb)?;
        if let Some(max_h) = cfg.resolution.max_height() {
            if h > max_h {
                let target_w = ((w as f32) * (max_h as f32 / h as f32)).round() as u32;
                img = resize(&img, target_w.max(2), max_h.max(2), FilterType::Triangle);
            }
        }

        let out_w = img.width();
        let out_h = img.height();
        let mut jpeg = Vec::with_capacity(64 * 1024);
        let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut jpeg), cfg.jpeg_quality());
        encoder.encode_image(&img).ok()?;
        Some((jpeg, out_w, out_h))
    }
}

#[cfg(not(windows))]
pub fn capture_screen_jpeg(_cfg: RemoteConfig) -> Option<(Vec<u8>, u32, u32)> {
    None
}
