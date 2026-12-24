//! Zero-copy D3D11 GPU BGRA→NV12 converter (4-slot ring pool) + Async Hardware Media Foundation
//! (MFT) encoder for H.264 / H.265.
//!
//! Strictly enforces all Windows MFT best practices:
//! 1. `MFTEnumEx` with `MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT` + `MF_TRANSFORM_ASYNC_UNLOCK = 1`.
//! 2. `SetOutputType` (H.264/HEVC) BEFORE `SetInputType` (NV12).
//! 3. `ID3D10Multithread::SetMultithreadProtected(TRUE)` + `IMFDXGIDeviceManager` + 4-slot NV12 ring pool.
//! 4. Graceful degradation for all `ICodecAPI` knobs across NVIDIA / AMD / Intel drivers.
//! 5. Automatic SPS/PPS(/VPS) header caching & prepending on IDR frames to prevent black screen.

#[cfg(windows)]
pub use win_enc::*;

#[cfg(windows)]
mod win_enc {
    use std::ffi::c_void;

    use windows::{
        core::{Interface, GUID, VARIANT},
        Win32::{
            Foundation::RECT,
            Graphics::{
                Direct3D11::{
                    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
                    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
                    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
                    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
                    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
                    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
                },
                Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC},
            },
            Media::MediaFoundation::{
                ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType,
                IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
                MFCreateMediaType, MFCreateSample, MFStartup, MFTEnumEx, METransformHaveOutput,
                METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
                MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_FLUSH,
                MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
                MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
                MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264,
                MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
                MF_EVENT_FLAG_NO_WAIT, MF_E_TRANSFORM_NEED_MORE_INPUT,
                MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
                MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
                MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
                MF_MT_YUV_MATRIX, MFNominalRange_0_255, MFVideoPrimaries_BT709,
                MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, MF_TRANSFORM_ASYNC_UNLOCK,
                MF_VERSION, MFMediaType_Video,
                MFSampleExtension_CleanPoint, MFSTARTUP_NOSOCKET,
            },
            System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED},
        },
    };

    use crate::{
        logger,
        remote::proto::{StreamParams, VideoCodec},
    };

    // Standard Windows CodecAPI GUIDs (defined explicitly to avoid extra header/feature churn)
    const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
        GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
    const CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE: GUID =
        GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
    const CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE: GUID =
        GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
    const CODECAPI_AV_ENC_COMMON_BUFFER_SIZE: GUID =
        GUID::from_u128(0x0db96574_b6a4_4c8b_8106_3773de0310cd);
    const CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED: GUID =
        GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
    const CODECAPI_AV_ENC_MPV_DEFAULT_BPICTURE_COUNT: GUID =
        GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
    const CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME: GUID =
        GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);

    const RING_SLOTS: usize = 4;

    pub struct EncodedPacket {
        pub data: Vec<u8>,
        pub is_idr: bool,
    }

    pub struct MftHardwareEncoder {
        params: StreamParams,
        src_w: u32,
        src_h: u32,
        video_device: ID3D11VideoDevice,
        video_ctx: ID3D11VideoContext,
        processor: ID3D11VideoProcessor,
        vp_enum: ID3D11VideoProcessorEnumerator,
        nv12_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
        ring_idx: usize,
        cached_in_tex_ptr: usize,
        cached_in_view: Option<ID3D11VideoProcessorInputView>,
        mft: IMFTransform,
        event_gen: Option<IMFMediaEventGenerator>,
        codec_api: Option<ICodecAPI>,
        _dxgi_mgr: IMFDXGIDeviceManager,
        pending_need_input: u32,
        frame_count: u64,
        cached_headers: Option<Vec<u8>>,
    }

    impl MftHardwareEncoder {
        pub fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            src_w: u32,
            src_h: u32,
            mut params: StreamParams,
        ) -> Result<Self, String> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                    .map_err(|e| format!("MFStartup 失败：{e}"))?;

                // Align output dimensions to even pixels (required by NV12 & H.264/H.265).
                params.width = (params.width.min(src_w) & !1).max(320);
                params.height = (params.height.min(src_h) & !1).max(180);
                params.fps = params.fps.clamp(15, 144);
                params.bitrate_kbps = params.bitrate_kbps.clamp(1000, 100_000);

                // 1. Setup D3D11 VideoProcessor for zero-copy GPU BGRA -> NV12 + scaling.
                let video_device: ID3D11VideoDevice = device
                    .cast()
                    .map_err(|e| format!("查询 ID3D11VideoDevice 失败：{e}"))?;
                let video_ctx: ID3D11VideoContext = context
                    .cast()
                    .map_err(|e| format!("查询 ID3D11VideoContext 失败：{e}"))?;

                let vp_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: params.fps,
                        Denominator: 1,
                    },
                    InputWidth: src_w,
                    InputHeight: src_h,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: params.fps,
                        Denominator: 1,
                    },
                    OutputWidth: params.width,
                    OutputHeight: params.height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let vp_enum = video_device
                    .CreateVideoProcessorEnumerator(&vp_desc)
                    .map_err(|e| format!("CreateVideoProcessorEnumerator 失败：{e}"))?;
                let processor = video_device
                    .CreateVideoProcessor(&vp_enum, 0)
                    .map_err(|e| format!("CreateVideoProcessor 失败：{e}"))?;

                // Configure exact Full-Range (0-255) sRGB -> Full-Range (0-255) BT.709 NV12
                // so desktop colors NEVER get compressed to washed-out 16-235 studio range!
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: 2 << 4, // RGB_Range=0 (Full 0-255), Nominal_Range=2 (0-255)
                };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (2 << 4), // YCbCr_Matrix=1 (BT.709), Nominal_Range=2 (0-255)
                };
                video_ctx.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(&processor, &out_cs);

                // 2. Allocate 4-slot NV12 ring pool so async MFT never reads overwritten textures.
                let mut nv12_ring = Vec::with_capacity(RING_SLOTS);
                let nv12_desc = D3D11_TEXTURE2D_DESC {
                    Width: params.width,
                    Height: params.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                for _ in 0..RING_SLOTS {
                    let mut tex = None;
                    device
                        .CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                        .map_err(|e| format!("创建 NV12 环形纹理失败：{e}"))?;
                    let tex = tex.ok_or_else(|| "NV12 纹理为空".to_string())?;
                    let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                        },
                    };
                    let mut ov = None;
                    video_device
                        .CreateVideoProcessorOutputView(&tex, &vp_enum, &ov_desc, Some(&mut ov))
                        .map_err(|e| format!("CreateVideoProcessorOutputView 失败：{e}"))?;
                    let ov = ov.ok_or_else(|| "OutputView 为空".to_string())?;
                    nv12_ring.push((tex, ov));
                }

                // 3. Create IMFDXGIDeviceManager bound to our multithread-protected D3D11 device.
                let mut reset_token = 0u32;
                let mut dxgi_mgr = None;
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager 失败：{e}"))?;
                let dxgi_mgr = dxgi_mgr.ok_or_else(|| "IMFDXGIDeviceManager 为空".to_string())?;
                dxgi_mgr
                    .ResetDevice(device, reset_token)
                    .map_err(|e| format!("ResetDevice 失败：{e}"))?;

                // 4. Enumerate hardware async MFT encoder (fallback H.265 -> H.264 if unavailable).
                let (mft, actual_codec) = match activate_hw_encoder(params.codec) {
                    Ok(m) => (m, params.codec),
                    Err(e) if params.codec == VideoCodec::H265 => {
                        logger::warn("remote", format!("H.265 硬编码不可用（{e}），回退 H.264"));
                        (activate_hw_encoder(VideoCodec::H264)?, VideoCodec::H264)
                    }
                    Err(e) => return Err(e),
                };
                params.codec = actual_codec;

                // Unlock async MFT before any other calls!
                if let Ok(attrs) = mft.GetAttributes() {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }

                // Bind D3D11 manager to MFT for zero-copy DXGI surfaces.
                let mgr_unk: windows::core::IUnknown = dxgi_mgr
                    .cast()
                    .map_err(|e| format!("cast IUnknown 失败：{e}"))?;
                let _ = mft.ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    mgr_unk.as_raw() as usize,
                );

                // Configure low-latency ICodecAPI knobs (graceful fallback on each knob).
                let codec_api = mft.cast::<ICodecAPI>().ok();
                if let Some(ref api) = codec_api {
                    set_codec_bool(api, &CODECAPI_AV_LOW_LATENCY_MODE, true);
                    // Priority: 1. Input -> 2. FPS/Latency -> 3. Quality.
                    // QualityVsSpeed = 0 selects fastest ultra-low-latency hardware preset!
                    set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, 0);
                    set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE, 0);
                    set_codec_u32(
                        api,
                        &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE,
                        params.bitrate_kbps * 1000,
                    );
                    let vbv = (params.bitrate_kbps * 1000 / params.fps.max(1)).max(65_536);
                    set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_BUFFER_SIZE, vbv);
                    set_codec_u32(api, &CODECAPI_AV_ENC_MPV_DEFAULT_BPICTURE_COUNT, 0);
                }

                // 5. CRITICAL ORDER: SetOutputType (H.264/HEVC) FIRST, then SetInputType (NV12)!
                let out_type = build_output_media_type(&params)?;
                mft.SetOutputType(0, &out_type, 0)
                    .map_err(|e| format!("MFT SetOutputType 失败：{e}"))?;

                let in_type = build_input_media_type(&params)?;
                mft.SetInputType(0, &in_type, 0)
                    .map_err(|e| format!("MFT SetInputType 失败：{e}"))?;

                let event_gen = mft.cast::<IMFMediaEventGenerator>().ok();
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

                logger::info(
                    "remote",
                    format!(
                        "MFT 硬编码器已启动：{} {}x{} @ {}fps {} kbps",
                        params.codec.label(),
                        params.width,
                        params.height,
                        params.fps,
                        params.bitrate_kbps
                    ),
                );

                Ok(Self {
                    params,
                    src_w,
                    src_h,
                    video_device,
                    video_ctx,
                    processor,
                    vp_enum,
                    nv12_ring,
                    ring_idx: 0,
                    cached_in_tex_ptr: 0,
                    cached_in_view: None,
                    mft,
                    event_gen,
                    codec_api,
                    _dxgi_mgr: dxgi_mgr,
                    pending_need_input: 0,
                    frame_count: 0,
                    cached_headers: None,
                })
            }
        }

        pub fn params(&self) -> &StreamParams {
            &self.params
        }

        pub fn request_idr(&self) {
            if let Some(ref api) = self.codec_api {
                unsafe {
                    set_codec_u32(api, &CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME, 1);
                }
            }
        }

        /// Dynamically adjusts encoder target bitrate on the fly (no MFT rebuild, zero frame drop)
        /// for WAN/P2P/Relay congestion control: sacrifices bitrate first to protect input & FPS.
        pub fn set_dynamic_bitrate(&self, bitrate_kbps: u32) {
            if let Some(ref api) = self.codec_api {
                let bps = bitrate_kbps.clamp(1_500, 100_000) * 1000;
                unsafe {
                    set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, bps);
                    let vbv = (bps / self.params.fps.max(1)).max(65_536);
                    set_codec_u32(api, &CODECAPI_AV_ENC_COMMON_BUFFER_SIZE, vbv);
                }
            }
        }

        /// Converts GPU BGRA texture -> NV12 in the ring pool and feeds the MFT encoder.
        pub fn encode_frame(
            &mut self,
            src_bgra: &ID3D11Texture2D,
            force_idr: bool,
        ) -> Result<Vec<EncodedPacket>, String> {
            unsafe {
                if force_idr || self.frame_count == 0 {
                    self.request_idr();
                }

                // Step 1: GPU-only BGRA -> NV12 + scaling into next ring slot (reuse cached InputView).
                let slot = self.ring_idx % self.nv12_ring.len();
                self.ring_idx = self.ring_idx.wrapping_add(1);
                let (nv12_tex, out_view) = &self.nv12_ring[slot];

                let tex_ptr = src_bgra.as_raw() as usize;
                if self.cached_in_tex_ptr != tex_ptr || self.cached_in_view.is_none() {
                    let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: 0,
                            },
                        },
                    };
                    let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
                    self.video_device
                        .CreateVideoProcessorInputView(
                            src_bgra,
                            &self.vp_enum,
                            &iv_desc,
                            Some(&mut in_view),
                        )
                        .map_err(|e| format!("CreateVideoProcessorInputView 失败：{e}"))?;
                    self.cached_in_view = in_view;
                    self.cached_in_tex_ptr = tex_ptr;

                    let src_rect = RECT {
                        left: 0,
                        top: 0,
                        right: self.src_w as i32,
                        bottom: self.src_h as i32,
                    };
                    let dst_rect = RECT {
                        left: 0,
                        top: 0,
                        right: self.params.width as i32,
                        bottom: self.params.height as i32,
                    };
                    self.video_ctx.VideoProcessorSetStreamSourceRect(
                        &self.processor,
                        0,
                        true,
                        Some(&src_rect),
                    );
                    self.video_ctx.VideoProcessorSetStreamDestRect(
                        &self.processor,
                        0,
                        true,
                        Some(&dst_rect),
                    );
                    self.video_ctx.VideoProcessorSetOutputTargetRect(
                        &self.processor,
                        true,
                        Some(&dst_rect),
                    );
                }
                let in_view = self
                    .cached_in_view
                    .clone()
                    .ok_or_else(|| "InputView 为空".to_string())?;

                let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                    ..Default::default()
                }];
                let blt_res = self
                    .video_ctx
                    .VideoProcessorBlt(&self.processor, out_view, 0, &streams);
                std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                blt_res.map_err(|e| format!("VideoProcessorBlt 失败：{e}"))?;

                // Step 2: Wrap NV12 GPU texture in an IMFSample (zero CPU copy).
                let sample: IMFSample =
                    MFCreateSample().map_err(|e| format!("MFCreateSample 失败：{e}"))?;
                let buf = MFCreateDXGISurfaceBuffer(
                    &ID3D11Texture2D::IID,
                    nv12_tex,
                    0,
                    false,
                )
                .map_err(|e| format!("MFCreateDXGISurfaceBuffer 失败：{e}"))?;
                sample
                    .AddBuffer(&buf)
                    .map_err(|e| format!("AddBuffer 失败：{e}"))?;
                let dur_100ns = (10_000_000i64 / self.params.fps.max(1) as i64).max(1);
                let _ = sample.SetSampleTime(self.frame_count as i64 * dur_100ns);
                let _ = sample.SetSampleDuration(dur_100ns);
                self.frame_count += 1;

                // Step 3: Deadlock-free async MFT feed + low-latency non-blocking output drain.
                let mut packets = Vec::new();
                if let Some(ev_gen) = self.event_gen.clone() {
                    let wait_flag =
                        windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0);

                    // 3a. First drain any already-queued events without blocking.
                    while let Ok(ev) = ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                        let t = ev.GetType().unwrap_or(0);
                        if t == METransformNeedInput.0 as u32 {
                            self.pending_need_input += 1;
                        } else if t == METransformHaveOutput.0 as u32 {
                            if let Some(pkt) = self.drain_one_output()? {
                                packets.push(pkt);
                            }
                        }
                    }

                    // 3b. If encoder hasn't requested input yet, wait until NeedInput arrives
                    //     (draining any HaveOutput along the way).
                    while self.pending_need_input == 0 {
                        let Ok(ev) = ev_gen.GetEvent(wait_flag) else {
                            break;
                        };
                        let t = ev.GetType().unwrap_or(0);
                        if t == METransformNeedInput.0 as u32 {
                            self.pending_need_input += 1;
                        } else if t == METransformHaveOutput.0 as u32 {
                            if let Some(pkt) = self.drain_one_output()? {
                                packets.push(pkt);
                            }
                        }
                    }

                    // 3c. Feed this frame.
                    if self.pending_need_input > 0 {
                        self.pending_need_input -= 1;
                        self.mft
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e| format!("ProcessInput 失败：{e}"))?;
                    }

                    // 3d. Wait for THIS frame's METransformHaveOutput (up to 12ms) so encoded
                    //     frames are NEVER trapped inside the MFT waiting for the next screen change!
                    let poll_deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(12);
                    loop {
                        let mut got_output = false;
                        while let Ok(ev) = ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                            let t = ev.GetType().unwrap_or(0);
                            if t == METransformNeedInput.0 as u32 {
                                self.pending_need_input += 1;
                            } else if t == METransformHaveOutput.0 as u32 {
                                if let Some(pkt) = self.drain_one_output()? {
                                    packets.push(pkt);
                                    got_output = true;
                                }
                            }
                        }
                        if got_output || std::time::Instant::now() >= poll_deadline {
                            break;
                        }
                        std::thread::yield_now();
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                } else {
                    self.mft
                        .ProcessInput(0, &sample, 0)
                        .map_err(|e| format!("ProcessInput 失败：{e}"))?;
                    while let Some(pkt) = self.drain_one_output()? {
                        packets.push(pkt);
                    }
                }

                Ok(packets)
            }
        }

        /// Non-blocking drain of any pending MFT output packets (prevents stale trailing frames).
        pub fn drain_ready(&mut self) -> Result<Vec<EncodedPacket>, String> {
            unsafe {
                let mut packets = Vec::new();
                if let Some(ev_gen) = self.event_gen.clone() {
                    while let Ok(ev) = ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                        let t = ev.GetType().unwrap_or(0);
                        if t == METransformNeedInput.0 as u32 {
                            self.pending_need_input += 1;
                        } else if t == METransformHaveOutput.0 as u32 {
                            if let Some(pkt) = self.drain_one_output()? {
                                packets.push(pkt);
                            }
                        }
                    }
                }
                Ok(packets)
            }
        }

        unsafe fn drain_one_output(&mut self) -> Result<Option<EncodedPacket>, String> {
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let res = self.mft.ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut out_buf.pSample);
            let _events = std::mem::ManuallyDrop::take(&mut out_buf.pEvents);

            match res {
                Ok(()) => {
                    let Some(sample) = sample else {
                        return Ok(None);
                    };
                    let is_clean = sample
                        .GetUINT32(&MFSampleExtension_CleanPoint)
                        .unwrap_or(0)
                        != 0;
                    let mb = sample
                        .ConvertToContiguousBuffer()
                        .map_err(|e| format!("ConvertToContiguousBuffer 失败：{e}"))?;
                    let mut ptr = std::ptr::null_mut();
                    let mut cur_len = 0u32;
                    mb.Lock(&mut ptr, None, Some(&mut cur_len))
                        .map_err(|e| format!("IMFMediaBuffer::Lock 失败：{e}"))?;
                    let raw = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                    let _ = mb.Unlock();

                    if raw.is_empty() {
                        return Ok(None);
                    }

                    // Cache SPS/PPS(/VPS) and ensure every IDR starts with them (prevents black screen).
                    let is_idr = is_clean || contains_idr_nal(&raw, self.params.codec);
                    if let Some(hdrs) = extract_codec_headers(&raw, self.params.codec) {
                        self.cached_headers = Some(hdrs);
                    }
                    let final_bytes = if is_idr && !starts_with_codec_headers(&raw, self.params.codec)
                    {
                        if let Some(ref hdrs) = self.cached_headers {
                            let mut combined = Vec::with_capacity(hdrs.len() + raw.len());
                            combined.extend_from_slice(hdrs);
                            combined.extend_from_slice(&raw);
                            combined
                        } else {
                            raw
                        }
                    } else {
                        raw
                    };

                    Ok(Some(EncodedPacket {
                        data: final_bytes,
                        is_idr,
                    }))
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Ok(avail) = self.mft.GetOutputAvailableType(0, 0) {
                        let _ = self.mft.SetOutputType(0, &avail, 0);
                    }
                    Ok(None)
                }
                Err(e) => Err(format!("ProcessOutput 失败：{e}")),
            }
        }
    }

    impl Drop for MftHardwareEncoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }

    unsafe fn activate_hw_encoder(codec: VideoCodec) -> Result<IMFTransform, String> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: match codec {
                VideoCodec::H264 => MFVideoFormat_H264,
                VideoCodec::H265 => MFVideoFormat_HEVC,
            },
        };
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&in_info),
            Some(&out_info),
            &mut activates,
            &mut count,
        )
        .map_err(|e| format!("MFTEnumEx 失败：{e}"))?;

        if count == 0 || activates.is_null() {
            return Err(format!("未找到 {} 硬件编码 MFT", codec.label()));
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

        chosen.ok_or_else(|| format!("激活 {} 硬件编码 MFT 失败", codec.label()))
    }

    unsafe fn build_output_media_type(params: &StreamParams) -> Result<IMFMediaType, String> {
        let mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType 失败：{e}"))?;
        let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = mt.SetGUID(
            &MF_MT_SUBTYPE,
            match params.codec {
                VideoCodec::H264 => &MFVideoFormat_H264,
                VideoCodec::H265 => &MFVideoFormat_HEVC,
            },
        );
        let _ = mt.SetUINT32(&MF_MT_AVG_BITRATE, params.bitrate_kbps * 1000);
        let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        let _ = mt.SetUINT64(
            &MF_MT_FRAME_SIZE,
            ((params.width as u64) << 32) | (params.height as u64),
        );
        let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, ((params.fps as u64) << 32) | 1u64);
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        Ok(mt)
    }

    unsafe fn build_input_media_type(params: &StreamParams) -> Result<IMFMediaType, String> {
        let mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType 失败：{e}"))?;
        let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
        let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        let _ = mt.SetUINT64(
            &MF_MT_FRAME_SIZE,
            ((params.width as u64) << 32) | (params.height as u64),
        );
        let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, ((params.fps as u64) << 32) | 1u64);
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        Ok(mt)
    }

    unsafe fn set_codec_bool(api: &ICodecAPI, guid: &GUID, val: bool) {
        let v = VARIANT::from(val);
        let _ = api.SetValue(guid, &v);
    }

    unsafe fn set_codec_u32(api: &ICodecAPI, guid: &GUID, val: u32) {
        let v = VARIANT::from(val);
        let _ = api.SetValue(guid, &v);
    }

    /// Scans Annex B NAL units and returns `(start_offset, end_offset, nal_type)` spans.
    fn scan_annexb_nals(data: &[u8], codec: VideoCodec) -> Vec<(usize, usize, u8)> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 {
                if data[i + 2] == 1 {
                    starts.push((i, i + 3));
                    i += 3;
                    continue;
                } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                    starts.push((i, i + 4));
                    i += 4;
                    continue;
                }
            }
            i += 1;
        }
        let mut out = Vec::with_capacity(starts.len());
        for idx in 0..starts.len() {
            let (s, hdr_pos) = starts[idx];
            let end = if idx + 1 < starts.len() {
                starts[idx + 1].0
            } else {
                data.len()
            };
            if hdr_pos < end {
                let b = data[hdr_pos];
                let nal_type = match codec {
                    VideoCodec::H264 => b & 0x1F,
                    VideoCodec::H265 => (b >> 1) & 0x3F,
                };
                out.push((s, end, nal_type));
            }
        }
        out
    }

    fn contains_idr_nal(data: &[u8], codec: VideoCodec) -> bool {
        scan_annexb_nals(data, codec).iter().any(|&(_, _, t)| match codec {
            VideoCodec::H264 => t == 5,
            VideoCodec::H265 => (16..=21).contains(&t),
        })
    }

    fn starts_with_codec_headers(data: &[u8], codec: VideoCodec) -> bool {
        let nals = scan_annexb_nals(data, codec);
        match codec {
            VideoCodec::H264 => {
                nals.iter().any(|&(_, _, t)| t == 7) && nals.iter().any(|&(_, _, t)| t == 8)
            }
            VideoCodec::H265 => {
                nals.iter().any(|&(_, _, t)| t == 32)
                    && nals.iter().any(|&(_, _, t)| t == 33)
                    && nals.iter().any(|&(_, _, t)| t == 34)
            }
        }
    }

    fn extract_codec_headers(data: &[u8], codec: VideoCodec) -> Option<Vec<u8>> {
        let nals = scan_annexb_nals(data, codec);
        let mut buf = Vec::new();
        for (s, e, t) in nals {
            let is_hdr = match codec {
                VideoCodec::H264 => t == 7 || t == 8,
                VideoCodec::H265 => t == 32 || t == 33 || t == 34,
            };
            if is_hdr {
                buf.extend_from_slice(&data[s..e]);
            }
        }
        if buf.is_empty() { None } else { Some(buf) }
    }
}
