//! Zero-copy Windows Media Foundation (MFT) hardware video decoder for H.264 / H.265.
//!
//! Bound to the viewer's D3D11 device via `IMFDXGIDeviceManager` so decoded frames come out
//! directly as GPU-resident `ID3D11Texture2D` (NV12) textures with zero CPU readback.

#[cfg(windows)]
pub use win_dec::*;

#[cfg(windows)]
mod win_dec {
    use std::ffi::c_void;

    use windows::{
        core::{Interface, GUID, VARIANT},
        Win32::{
            Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Media::MediaFoundation::{
                ICodecAPI, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample,
                IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
                MFCreateSample, MFStartup, MFTEnumEx, MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
                MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
                MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO,
                MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
                MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_FRAME_SIZE,
                MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
                MFMediaType_Video, MFSTARTUP_NOSOCKET,
            },
            System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED},
        },
    };

    use crate::{logger, remote::proto::VideoCodec};

    const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
        GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

    pub struct DecodedGpuFrame {
        pub texture: ID3D11Texture2D,
        pub subresource_idx: u32,
        pub width: u32,
        pub height: u32,
        /// Keeps the underlying `IMFSample` alive until after GPU `VideoProcessorBlt` finishes.
        pub _sample_guard: IMFSample,
    }

    pub struct MftHardwareDecoder {
        pub codec: VideoCodec,
        mft: IMFTransform,
        _dxgi_mgr: IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        frame_idx: u64,
    }

    impl MftHardwareDecoder {
        pub fn new(
            device: &ID3D11Device,
            codec: VideoCodec,
            width: u32,
            height: u32,
        ) -> Result<Self, String> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                    .map_err(|e| format!("MFStartup 失败：{e}"))?;

                let mut reset_token = 0u32;
                let mut dxgi_mgr = None;
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager 失败：{e}"))?;
                let dxgi_mgr = dxgi_mgr.ok_or_else(|| "IMFDXGIDeviceManager 为空".to_string())?;
                dxgi_mgr
                    .ResetDevice(device, reset_token)
                    .map_err(|e| format!("ResetDevice 失败：{e}"))?;

                let mft = activate_decoder_mft(codec)?;
                if let Ok(attrs) = mft.GetAttributes() {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                    // Critical for MSH264DecoderMFT / HEVC MFT: setting MF_LOW_LATENCY on
                    // MFT attributes BEFORE SetInputType disables multi-frame reorder buffering!
                    let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
                }

                let mgr_unk: windows::core::IUnknown = dxgi_mgr
                    .cast()
                    .map_err(|e| format!("cast IUnknown 失败：{e}"))?;
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_unk.as_raw() as usize);

                if let Ok(api) = mft.cast::<ICodecAPI>() {
                    let v = VARIANT::from(true);
                    let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v);
                }

                // Input type: H.264 or H.265 Annex B
                let in_type =
                    MFCreateMediaType().map_err(|e| format!("MFCreateMediaType 失败：{e}"))?;
                let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                let _ = in_type.SetGUID(
                    &MF_MT_SUBTYPE,
                    match codec {
                        VideoCodec::H264 => &MFVideoFormat_H264,
                        VideoCodec::H265 => &MFVideoFormat_HEVC,
                    },
                );
                let _ = in_type.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    ((width.max(320) as u64) << 32) | (height.max(180) as u64),
                );
                mft.SetInputType(0, &in_type, 0)
                    .map_err(|e| format!("解码器 SetInputType 失败：{e}"))?;

                select_nv12_output_type(&mft)?;

                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

                logger::info(
                    "remote",
                    format!("MFT 硬解码器已就绪：{} {}x{}", codec.label(), width, height),
                );

                Ok(Self {
                    codec,
                    mft,
                    _dxgi_mgr: dxgi_mgr,
                    width: width.max(320),
                    height: height.max(180),
                    frame_idx: 0,
                })
            }
        }

        /// Flushes internal MFT reorder/error state so the next IDR keyframe decodes cleanly.
        pub fn flush(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = self
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
        }

        /// Feeds one Annex B frame and returns any GPU-resident NV12 frames produced.
        pub fn decode_frame(&mut self, annexb: &[u8]) -> Result<Vec<DecodedGpuFrame>, String> {
            unsafe {
                let sample = MFCreateSample().map_err(|e| format!("MFCreateSample 失败：{e}"))?;
                let buf = MFCreateMemoryBuffer(annexb.len() as u32)
                    .map_err(|e| format!("MFCreateMemoryBuffer 失败：{e}"))?;
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)
                    .map_err(|e| format!("MemoryBuffer::Lock 失败：{e}"))?;
                std::ptr::copy_nonoverlapping(annexb.as_ptr(), ptr, annexb.len());
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(annexb.len() as u32);
                sample
                    .AddBuffer(&buf)
                    .map_err(|e| format!("AddBuffer 失败：{e}"))?;
                let ts = self.frame_idx as i64 * 166_667;
                let _ = sample.SetSampleTime(ts);
                let _ = sample.SetSampleDuration(166_667);
                self.frame_idx += 1;

                let _ = self.mft.ProcessInput(0, &sample, 0);

                let mut out_frames = Vec::new();
                for _ in 0..4 {
                    let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: std::mem::ManuallyDrop::new(None),
                        dwStatus: 0,
                        pEvents: std::mem::ManuallyDrop::new(None),
                    };
                    let mut status = 0u32;
                    let res =
                        self.mft
                            .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
                    let out_sample = std::mem::ManuallyDrop::take(&mut out_buf.pSample);
                    let _events = std::mem::ManuallyDrop::take(&mut out_buf.pEvents);

                    match res {
                        Ok(()) => {
                            if let Some(s) = out_sample {
                                if let Some(gpu_frame) = self.extract_gpu_texture(s) {
                                    out_frames.push(gpu_frame);
                                }
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            let _ = select_nv12_output_type(&self.mft);
                            if let Ok(mt) = self.mft.GetOutputCurrentType(0) {
                                if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                                    let w = (packed >> 32) as u32;
                                    let h = (packed & 0xffff_ffff) as u32;
                                    if w > 0 && h > 0 {
                                        self.width = w;
                                        self.height = h;
                                    }
                                }
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                        Err(_) => break,
                    }
                }
                Ok(out_frames)
            }
        }

        unsafe fn extract_gpu_texture(&self, sample: IMFSample) -> Option<DecodedGpuFrame> {
            let buf = sample.GetBufferByIndex(0).ok()?;
            let dxgi_buf: IMFDXGIBuffer = buf.cast().ok()?;
            let mut tex_ptr: *mut c_void = std::ptr::null_mut();
            dxgi_buf
                .GetResource(&ID3D11Texture2D::IID, &mut tex_ptr)
                .ok()?;
            if tex_ptr.is_null() {
                return None;
            }
            let texture: ID3D11Texture2D = ID3D11Texture2D::from_raw(tex_ptr);
            let subresource_idx = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
            Some(DecodedGpuFrame {
                texture,
                subresource_idx,
                width: self.width,
                height: self.height,
                _sample_guard: sample,
            })
        }
    }

    impl Drop for MftHardwareDecoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }

    unsafe fn select_nv12_output_type(mft: &IMFTransform) -> Result<(), String> {
        let mut idx = 0u32;
        while let Ok(mt) = mft.GetOutputAvailableType(0, idx) {
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    mft.SetOutputType(0, &mt, 0)
                        .map_err(|e| format!("解码器 SetOutputType(NV12) 失败：{e}"))?;
                    return Ok(());
                }
            }
            idx += 1;
        }
        Err("解码器不支持 NV12 输出".to_string())
    }

    unsafe fn activate_decoder_mft(codec: VideoCodec) -> Result<IMFTransform, String> {
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: match codec {
                VideoCodec::H264 => MFVideoFormat_H264,
                VideoCodec::H265 => MFVideoFormat_HEVC,
            },
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&in_info),
            Some(&out_info),
            &mut activates,
            &mut count,
        )
        .map_err(|e| format!("枚举解码器 MFT 失败：{e}"))?;

        if count == 0 || activates.is_null() {
            return Err(format!("未找到 {} 解码器 MFT", codec.label()));
        }

        let slice = std::slice::from_raw_parts_mut(activates, count as usize);
        let mut chosen = None;
        for act in slice.iter_mut() {
            if chosen.is_none() {
                if let Some(a) = act {
                    if let Ok(mft) = a.ActivateObject::<IMFTransform>() {
                        chosen = Some(mft);
                    }
                }
            }
            *act = None;
        }
        CoTaskMemFree(Some(activates as *const c_void));

        chosen.ok_or_else(|| format!("激活 {} 解码器 MFT 失败", codec.label()))
    }
}
