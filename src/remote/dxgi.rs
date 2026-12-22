//! Sub-millisecond Windows DXGI Desktop Duplication capture (Direct3D 11 GPU framebuffer).
//!
//! Advantages over GDI `BitBlt`:
//! - Captures directly from the GPU swapchain in < 1 ms (zero window-composition stall).
//! - Works smoothly on borderless/DX11/DX12 games.
//! - Skips unchanged frames via `DXGI_ERROR_WAIT_TIMEOUT`, saving CPU & bandwidth.
//! - Falls back transparently to `CaptureSession` (GDI) if DXGI is unavailable (e.g. UAC / RDP).

#[cfg(windows)]
pub struct DxgiCapture {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    dupl: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[cfg(windows)]
pub enum DxgiFrame {
    /// A brand-new BGRA framebuffer is now available in `DxgiCapture::bgra`.
    NewFrame,
    /// Screen did not change within the wait timeout (caller can skip encoding).
    Unchanged,
    /// Duplication lost (resolution change / UAC / fullscreen switch); caller should re-init or fallback.
    Lost,
}

#[cfg(windows)]
impl DxgiCapture {
    pub fn new() -> Option<Self> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput1};

        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;

            let device = device?;
            let context = context?;
            let dxgi_device: IDXGIDevice = device.cast().ok()?;
            let adapter = dxgi_device.GetAdapter().ok()?;
            let output = adapter.EnumOutputs(0).ok()?;
            let output1: IDXGIOutput1 = output.cast().ok()?;
            let dupl = output1.DuplicateOutput(&device).ok()?;
            let desc = dupl.GetDesc();
            let width = desc.ModeDesc.Width;
            let height = desc.ModeDesc.Height;
            if width == 0 || height == 0 {
                return None;
            }

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };

            let mut staging = None;
            device
                .CreateTexture2D(&tex_desc, None, Some(&mut staging))
                .ok()?;
            let staging = staging?;
            let bgra = vec![0u8; (width as usize) * (height as usize) * 4];

            Some(Self {
                device,
                context,
                dupl,
                staging,
                width,
                height,
                bgra,
            })
        }
    }

    /// Acquires the next desktop frame into `self.bgra` (tightly packed BGRA).
    pub fn acquire_frame(&mut self, timeout_ms: u32) -> DxgiFrame {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        };
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        };

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self
                .dupl
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return DxgiFrame::Unchanged,
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return DxgiFrame::Lost,
                Err(_) => return DxgiFrame::Lost,
            }

            let Some(res) = resource else {
                let _ = self.dupl.ReleaseFrame();
                return DxgiFrame::Unchanged;
            };

            let tex_res: Result<ID3D11Texture2D, _> = res.cast();
            if let Ok(tex) = tex_res {
                self.context.CopyResource(&self.staging, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if self
                    .context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .is_ok()
                {
                    let dst_stride = (self.width as usize) * 4;
                    let src_stride = mapped.RowPitch as usize;
                    let src_base = mapped.pData as *const u8;
                    if src_stride == dst_stride {
                        std::ptr::copy_nonoverlapping(
                            src_base,
                            self.bgra.as_mut_ptr(),
                            dst_stride * (self.height as usize),
                        );
                    } else {
                        for y in 0..(self.height as usize) {
                            std::ptr::copy_nonoverlapping(
                                src_base.add(y * src_stride),
                                self.bgra.as_mut_ptr().add(y * dst_stride),
                                dst_stride,
                            );
                        }
                    }
                    self.context.Unmap(&self.staging, 0);
                }
            }

            let _ = self.dupl.ReleaseFrame();
            let _ = &self.device;
            DxgiFrame::NewFrame
        }
    }
}

#[cfg(not(windows))]
pub struct DxgiCapture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[cfg(not(windows))]
pub enum DxgiFrame {
    NewFrame,
    Unchanged,
    Lost,
}

#[cfg(not(windows))]
impl DxgiCapture {
    pub fn new() -> Option<Self> {
        None
    }
    pub fn acquire_frame(&mut self, _timeout_ms: u32) -> DxgiFrame {
        DxgiFrame::Lost
    }
}
