//! VAAPI H.264 encoder implementing `vacc_core::Encoder`.
//!
//! Ports the validated C probe flow (see memory `h264_encode_probe.md`):
//! packed SPS/PPS/slice headers, driver-internal VME (no per-MB buffer),
//! CAVLC, CQP rate control, single reference.

use libva::buffer::{
    BufferType, EncPackedHeaderParameter, EncPackedHeaderType,
    EncPictureParameterBufferH264, EncSequenceParameterBufferH264,
    EncSliceParameterBufferH264, H264EncPicFields, H264EncSeqFields, MappedCodedBuffer, PictureH264,
};
use libva::{
    Buffer, Config, Context, Display, EncCodedBuffer, Image, Picture, SurfaceMemoryDescriptor,
    VAEntrypoint, VAProfile, VAConfigAttrib, VAConfigAttribType, VARectangle,
};
use std::collections::VecDeque;
use std::rc::Rc;
use vacc_core::encoder::{EncodedFrame, Encoder, EncoderConfig, EncoderInfo, FrameKind, InputFrame};
use vacc_core::session::Extent2D;

use super::Error;
use crate::h264;

/// Number of surfaces in the reference pool. Must exceed max_ref_frames so
/// a surface is never overwritten before the driver stops using it as a
/// reference.
const NSURFACES: usize = 6;

/// 按 macroblock 数/帧率选择 H.264 level_idc。
///
/// 之前固定 3.1，1080p60/4K 都是不合规的 SPS；这里按 H.264 表的
/// MaxFS/MaxMBPS 选择最低可用 level。
fn h264_level_idc(width: u32, height: u32, fps_num: u32, fps_den: u32) -> u8 {
    let mb = u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16));
    let den = u64::from(fps_den.max(1));
    let fps = (u64::from(fps_num.max(1)) + den - 1) / den;
    let mbps = mb.saturating_mul(fps.max(1));
    const LEVELS: [(u64, u64, u8); 7] = [
        (3600, 108_000, 31),   // 3.1
        (5120, 216_000, 32),   // 3.2
        (8192, 245_760, 40),   // 4.0
        (8704, 522_240, 42),   // 4.2
        (22_080, 589_824, 50), // 5.0
        (36_864, 983_040, 51), // 5.1
        (36_864, 2_073_600, 52), // 5.2
    ];
    for &(max_fs, max_mbps, level) in &LEVELS {
        if mb <= max_fs && mbps <= max_mbps {
            return level;
        }
    }
    52
}

/// VAAPI H.264 encoder.
pub struct VaapiEncoder {
    /// Must outlive the context.
    #[allow(dead_code)]
    config: Config,
    context: Rc<Context>,
    surfaces: Vec<libva::Surface<()>>,

    width: u32,
    height: u32,
    qp: u8,
    intra_period: u32,
    fps_num: u32,
    fps_den: u32,
    frame_index: u32,
    /// 按分辨率和帧率计算的 H.264 level_idc。
    level_idc: u8,
    /// 复用的 coded buffer；4K 一个约 16.7MB，避免每帧分配/释放。
    coded_pool: Vec<EncCodedBuffer>,
    /// 已提交、尚未 sync/读取的帧；延迟 sync 让 GPU 编码和下一帧准备重叠。
    pending: VecDeque<PendingFrame>,
    /// 创建 VPP 上下文用的 display；与 `context` 同源。
    #[allow(dead_code)]
    display: Rc<Display>,
    /// RGB→NV12 的 VideoProc 上下文；驱动不支持时为 None。
    #[allow(dead_code)]
    vpp: Option<Vpp>,
}

/// VideoProc（VPP）转换上下文；只做格式转换，不缩放。
///
/// 直接持有原始 VAConfigID/VAContextID：vacc-libva 的 `Buffer` 在创建后
/// 会立即销毁 `ProcPipelineParameterBuffer` 包装体，而 iHD 在
/// `vaEndPicture` 才解析 pipeline 参数里的 region 指针，因此这里必须
/// 自己保证参数与 region 存活到 end。
struct Vpp {
    display: Rc<Display>,
    config: libva::VAConfigID,
    context: libva::VAContextID,
}

impl Drop for Vpp {
    fn drop(&mut self) {
        let dpy = self.display.handle();
        // SAFETY：id 由本结构创建，销毁一次。
        unsafe {
            libva::vaDestroyContext(dpy, self.context);
            libva::vaDestroyConfig(dpy, self.config);
        }
    }
}

/// 流水线深度：提交当前帧后最多保留 1 帧未 sync。
const MAX_PENDING: usize = 1;

/// VPP 输出颜色标准；与 CPU convert 的 BT.709 系数保持一致。
const VPP_COLOR_STANDARD_BT709: u32 = 2;

struct PendingFrame {
    surface_idx: usize,
    coded: EncCodedBuffer,
    frame_index: u32,
    timestamp: i64,
    is_idr: bool,
    poc_lsb: u16,
}

impl VaapiEncoder {
    /// Open a display and create an H.264 encoder from `config`.
    pub fn open(config: &EncoderConfig) -> Result<Self, Error> {
        let device = crate::device::VaapiEncoderDevice::new()?;
        Self::open_on(device.display(), config)
    }

    /// Create an encoder on an existing display.
    pub fn open_on(display: &Rc<Display>, config: &EncoderConfig) -> Result<Self, Error> {
        config.validate().map_err(Error::InvalidState)?;
        if config.codec != vacc_core::VideoCodec::EncodeH264 {
            return Err(Error::CodecNotSupported(format!(
                "vaapi-encode supports EncodeH264 only (got {:?})",
                config.codec
            )));
        }

        let width = config.width;
        let height = config.height;
        let profile = VAProfile::VAProfileH264Main;
        if !display
            .query_config_entrypoints(profile)
            .map(|eps| eps.contains(&VAEntrypoint::VAEntrypointEncSlice))
            .unwrap_or(false)
        {
            return Err(Error::CodecNotSupported(
                "VAProfileH264Main + VAEntrypointEncSlice not supported".into(),
            ));
        }

        // Config attributes: CQP rate control, NV12 render format, packed
        // SPS/PICTURE/SLICE headers.
        let attrs = vec![
            VAConfigAttrib {
                type_: VAConfigAttribType::VAConfigAttribRateControl,
                value: 0x0000_0010, // VA_RC_CQP
            },
            VAConfigAttrib {
                type_: VAConfigAttribType::VAConfigAttribRTFormat,
                value: 1,           // VA_RT_FORMAT_YUV420
            },
            VAConfigAttrib {
                type_: VAConfigAttribType::VAConfigAttribEncPackedHeaders,
                value: 0x7, // SEQUENCE|PICTURE|SLICE
            },
        ];
        let cfg = display
            .create_config(
                attrs,
                profile,
                VAEntrypoint::VAEntrypointEncSlice,
            )
            .map_err(|e| Error::EncoderInit(format!("vaCreateConfig: {}", e)))?;

        let surfaces = display
            .create_surfaces::<()>(
                1,
                Some(0x3231_564E), // VA_FOURCC_NV12 (must match input layout)
                width,
                height,
                None,
                vec![(); NSURFACES],
            )
            .map_err(|e| Error::EncoderInit(format!("vaCreateSurfaces: {}", e)))?;

        let context = display
            .create_context(&cfg, width, height, Some(&surfaces), true)
            .map_err(|e| Error::EncoderInit(format!("vaCreateContext: {}", e)))?;

        let vpp = create_vpp(display, width, height);
        if vpp.is_some() {
            // VPP 只覆盖图像区域；padding 需要保持黑色。
            for surface in &surfaces {
                if let Ok(mut image) = Image::derive_from(surface, (width, height)) {
                    image.as_mut().fill(0);
                }
            }
        }

        Ok(Self {
            config: cfg,
            context,
            surfaces,
            width,
            height,
            qp: config.qp,
            intra_period: config.intra_period,
            fps_num: config.fps_num,
            fps_den: config.fps_den,
            frame_index: 0,
            level_idc: h264_level_idc(width, height, config.fps_num, config.fps_den),
            coded_pool: Vec::new(),
            pending: VecDeque::new(),
            display: Rc::clone(display),
            vpp,
        })
    }

    /// 驱动是否接受 dmabuf 零拷贝路径（VideoProc 可用）。
    pub fn supports_vpp(&self) -> bool {
        self.vpp.is_some()
    }

    /// Upload one NV12 frame into a driver surface.
    fn upload_frame(&self, surface: &libva::Surface<()>, frame: &InputFrame) -> Result<(), Error> {
        if frame.width != self.width || frame.height != self.height {
            return Err(Error::InvalidState(format!(
                "input frame {}x{} does not match encoder {}x{}",
                frame.width,
                frame.height,
                self.width,
                self.height
            )));
        }
        let mut img = Image::derive_from(surface, (self.width, self.height))
            .map_err(|e| Error::VaApi(format!("vaDeriveImage: {}", e)))?;
        // Copy plane geometry before taking the mutable data borrow.
        let y_off = img.image().offsets[0] as usize;
        let y_pitch = img.image().pitches[0] as usize;
        let uv_off = img.image().offsets[1] as usize;
        let uv_pitch = img.image().pitches[1] as usize;
        let data = img.as_mut();

        // Y plane.
        for row in 0..self.height as usize {
            let src = &frame.y[row * frame.y_pitch..row * frame.y_pitch + self.width as usize];
            let dst = &mut data[y_off + row * y_pitch..y_off + row * y_pitch + self.width as usize];
            dst.copy_from_slice(src);
        }
        // Interleaved UV plane (width bytes per row).
        for row in 0..(self.height / 2) as usize {
            let src = &frame.uv[row * frame.uv_pitch..row * frame.uv_pitch + self.width as usize];
            let dst = &mut data[uv_off + row * uv_pitch..uv_off + row * uv_pitch + self.width as usize];
            dst.copy_from_slice(src);
        }
        // Drop unmaps the image buffer.
        Ok(())
    }

    /// Build the per-frame sequence parameter buffer (contents are static;
    /// the VA buffer itself must be recreated per picture because `Buffer`
    /// owns its VABufferID).
    fn seq_buffer(&self) -> Buffer {
        let seq_fields = H264EncSeqFields::new(
            1, // chroma_format_idc (4:2:0)
            1, // frame_mbs_only_flag
            0, // mb_adaptive_frame_field_flag
            0, // seq_scaling_matrix_present_flag
            1, // direct_8x8_inference_flag
            0, // log2_max_frame_num_minus4
            0, // pic_order_cnt_type
            4, // log2_max_pic_order_cnt_lsb_minus4
            0, // delta_pic_order_always_zero_flag
        );
        let seq = EncSequenceParameterBufferH264::new(
            0,                        // seq_parameter_set_id
            self.level_idc,           // H.264 level_idc
            self.intra_period,        // intra_period
            self.intra_period,        // intra_idr_period
            1,                        // ip_period
            500_000,        // bits_per_second (nominal; CQP ignores it)
            1,                        // max_num_ref_frames
            (self.width / 16) as u16, // picture_width_in_mbs
            (self.height / 16) as u16,
            &seq_fields,
            0, // bit_depth_luma_minus8
            0, // bit_depth_chroma_minus8
            0, // num_ref_frames_in_pic_order_cnt_cycle
            0, // offset_for_non_ref_pic
            0, // offset_for_top_to_bottom_field
            [0i32; 256],              // offset_for_ref_frame
            None,                     // frame_crop
            None,                     // vui_fields
            0,                        // aspect_ratio_idc
            0,                        // sar_width
            0,                        // sar_height
            0,                        // num_units_in_tick
            0,                        // time_scale
        );
        self.context
            .create_buffer(BufferType::EncSequenceParameter(
                libva::buffer::EncSequenceParameter::H264(seq),
            ))
            .expect("seq param buffer")
    }

    /// Build packed SPS parameter + data buffers.
    fn sps_buffers(&self) -> (Buffer, Buffer) {
        let sps_rbsp = h264::make_sps(
            self.width / 16,
            self.height / 16,
            u32::from(self.level_idc),
            1,
        );
        // Packed data: start code + NAL header (ref_idc=3, type=7) + EPB'd RBSP.
        let mut sps_pk = Vec::with_capacity(4 + sps_rbsp.len());
        sps_pk.extend_from_slice(&[0, 0, 1, 0x67]);
        sps_pk.extend_from_slice(&sps_rbsp);
        (
            self.context
                .create_buffer(BufferType::EncPackedHeaderParameter(
                    EncPackedHeaderParameter::new(
                        // H264_SPS == Sequence in current VA API.
                        EncPackedHeaderType::Sequence,
                        (sps_pk.len() as u32) * 8,
                        true,
                    ),
                ))
                .expect("sps param buffer"),
            self.context
                .create_buffer(BufferType::EncPackedHeaderData(sps_pk))
                .expect("sps data buffer"),
        )
    }

    /// Build packed PPS parameter + data buffers.
    fn pps_buffers(&self) -> (Buffer, Buffer) {
        let pps_rbsp = h264::make_pps();
        // Packed data: start code + NAL header (ref_idc=1, type=8) + EPB'd RBSP.
        let mut pps_pk = Vec::with_capacity(4 + pps_rbsp.len());
        pps_pk.extend_from_slice(&[0, 0, 1, 0x28]);
        pps_pk.extend_from_slice(&pps_rbsp);
        (
            self.context
                .create_buffer(BufferType::EncPackedHeaderParameter(
                    EncPackedHeaderParameter::new(
                        // H264_PPS == Picture in current VA API.
                        EncPackedHeaderType::Picture,
                        (pps_pk.len() as u32) * 8,
                        true,
                    ),
                ))
                .expect("pps param buffer"),
            self.context
                .create_buffer(BufferType::EncPackedHeaderData(pps_pk))
                .expect("pps data buffer"),
        )
    }

    /// Collect coded segments from the coded buffer into Annex B bytes.
    fn read_coded(coded: &libva::buffer::EncCodedBuffer) -> Result<Vec<u8>, Error> {
        const VA_CODED_BUF_STATUS_BAD_BITSTREAM: u32 = 1 << 2;
        let mapped = MappedCodedBuffer::new(coded)
            .map_err(|e| Error::VaApi(format!("vaMapBuffer(coded): {}", e)))?;
        let mut out = Vec::new();
        for seg in mapped.iter() {
            if seg.status & VA_CODED_BUF_STATUS_BAD_BITSTREAM != 0 {
                eprintln!(
                    "bad-bitstream segment: status={:#x} bit_offset={} len={} head={:02x?}",
                    seg.status,
                    seg.bit_offset,
                    seg.buf.len(),
                    &seg.buf[..seg.buf.len().min(64)]
                );
                return Err(Error::CodecError("driver reported bad bitstream".into()));
            }
            // Driver segments already contain start codes.
            out.extend_from_slice(seg.buf);
        }
        Ok(out)
    }
}

impl Encoder for VaapiEncoder {
    type Error = Error;

    fn new(config: &EncoderConfig) -> Result<Self, Self::Error>
    where
        Self: Sized,
    {
        Self::open(config)
    }

    fn info(&self) -> EncoderInfo {
        EncoderInfo {
            backend: "vaapi".into(),
            codec: vacc_core::VideoCodec::EncodeH264,
            coded_size: Extent2D::new(self.width, self.height),
            qp: self.qp,
            fps_num: self.fps_num,
            fps_den: self.fps_den,
        }
    }

    fn encode(&mut self, frame: &InputFrame, timestamp: i64) -> Result<Vec<EncodedFrame>, Self::Error> {
        let idx = (self.frame_index as usize) % self.surfaces.len();
        // 1. 上传 CPU 像素，再走统一提交逻辑。
        self.upload_frame(&self.surfaces[idx], frame)?;
        self.submit_picture(idx, timestamp)
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>, Self::Error> {
        let mut out = Vec::with_capacity(self.pending.len());
        while !self.pending.is_empty() {
            out.push(self.drain_one()?);
        }
        Ok(out)
    }
}

impl VaapiEncoder {
    /// 用 VPP 把已经是 VA surface 的 RGB 帧转成 NV12 并提交编码。
    ///
    /// 驱动不支持 VideoProc 时返回 `CodecNotSupported`，调用方回退 CPU 路径。
    /// VPP 输出 sync 完成后源 surface 即可销毁。
    pub fn encode_va_surface<D>(
        &mut self,
        source: libva::Surface<D>,
        timestamp: i64,
    ) -> Result<Vec<EncodedFrame>, Error>
    where
        D: SurfaceMemoryDescriptor,
    {
        let vpp = self
            .vpp
            .as_ref()
            .ok_or_else(|| Error::CodecNotSupported("VA-API VPP unavailable".into()))?;
        let idx = (self.frame_index as usize) % self.surfaces.len();
        Self::vpp_blit(vpp, &source, &self.surfaces[idx])?;
        // 源 surface 在 VPP 结束后即可释放；编码只读 NV12 目标。
        self.surfaces[idx]
            .sync()
            .map_err(|e| Error::VaApi(format!("VPP sync: {}", e)))?;
        self.submit_picture(idx, timestamp)
    }

    /// 把 source surface 用 VideoProc 转成 NV12，写入 `dst`。
    ///
    /// 只做格式转换：输入/输出区域都取源尺寸；padding 区域保持
    /// 编码器 surface 创建时的零值。直接用原始 libva 调用，保证
    /// pipeline 参数和 region 在 `vaEndPicture` 之前一直有效。
    fn vpp_blit<D: SurfaceMemoryDescriptor>(
        vpp: &Vpp,
        source: &libva::Surface<D>,
        dst: &libva::Surface<()>,
    ) -> Result<(), Error> {
        let dpy = vpp.display.handle();
        let (width, height) = source.size();
        let rect = VARectangle {
            x: 0,
            y: 0,
            width: width as u16,
            height: height as u16,
        };
        let mut params = libva::VAProcPipelineParameterBuffer {
            surface: source.id(),
            surface_region: &rect,
            surface_color_standard: VPP_COLOR_STANDARD_BT709,
            output_region: &rect,
            output_color_standard: VPP_COLOR_STANDARD_BT709,
            ..Default::default()
        };
        let mut buffer: libva::VABufferID = 0;
        // SAFETY：所有指针在 vaEndPicture 之前都保持有效；id 在结束时销毁。
        unsafe {
            vpp_check(
                libva::vaCreateBuffer(
                    dpy,
                    vpp.context,
                    libva::VABufferType::VAProcPipelineParameterBufferType,
                    std::mem::size_of::<libva::VAProcPipelineParameterBuffer>() as u32,
                    1,
                    &mut params as *mut _ as *mut std::ffi::c_void,
                    &mut buffer,
                ),
                "VPP pipeline buffer",
            )?;
            let result = vpp_check(libva::vaBeginPicture(dpy, vpp.context, dst.id()), "VPP begin")
                .and_then(|()| vpp_check(libva::vaRenderPicture(dpy, vpp.context, &mut buffer, 1), "VPP render"))
                .and_then(|()| vpp_check(libva::vaEndPicture(dpy, vpp.context), "VPP end"));
            libva::vaDestroyBuffer(dpy, buffer);
            result?;
        }
        Ok(())
    }

    /// 提交一帧已经写入 `self.surfaces[idx]` 的 NV12 数据。
    fn submit_picture(
        &mut self,
        idx: usize,
        timestamp: i64,
    ) -> Result<Vec<EncodedFrame>, Error> {
        let is_idr = self.frame_index == 0 || self.frame_index.is_multiple_of(self.intra_period);
        let nmb = (self.width / 16) * (self.height / 16);
        let frame_num = (self.frame_index & 0xF) as u16;
        let poc_lsb = (self.frame_index & 0xFF) as u16;

        // 2. Per-frame buffers. coded buffer 很大（4K ~16.7MB），复用池。
        let coded = match self.coded_pool.pop() {
            Some(coded) => coded,
            None => self
                .context
                .create_enc_coded((self.width * self.height * 2) as usize)
                .map_err(|e| Error::VaApi(format!("create coded buffer: {}", e)))?,
        };

        let curr = PictureH264::new(self.surfaces[idx].id(), self.frame_index, 0, 0, 0);
        // Previous-frame reference (PictureH264 is not Clone; rebuild from
        // primitives where needed).
        let prev: Option<(u32, u32)> = if is_idr {
            None
        } else {
            let prev_idx = ((self.frame_index - 1) as usize) % self.surfaces.len();
            Some((self.surfaces[prev_idx].id(), self.frame_index - 1))
        };
        let refs: [PictureH264; 16] = std::array::from_fn(|i| {
            match (prev, i) {
                (Some((pid, pidx)), 0) => PictureH264::new(pid, pidx, 0x8 /* SHORT_TERM_REFERENCE */, 0, 0),
                _ => PictureH264::new(0, 0, 0, 0, 0),
            }
        });
        let pic_fields = H264EncPicFields::new(
            if is_idr { 1 } else { 0 }, // idr_pic_flag
            1,                          // reference_pic_flag
            0,                          // entropy_coding_mode_flag (CAVLC)
            0,                          // weighted_pred_flag
            0,                          // weighted_bipred_idc
            0,                          // constrained_intra_pred_flag
            0,                          // transform_8x8_mode_flag
            0,                          // deblocking_filter_control_present_flag (matches C probe)
            0,                          // redundant_pic_cnt_present_flag
            1,                          // pic_order_present_flag
            0,                          // pic_scaling_matrix_present_flag
        );
        let pic_param = EncPictureParameterBufferH264::new(
            curr,
            refs,
            coded.id(),
            0, // pic_parameter_set_id
            0, // seq_parameter_set_id
            0, // last_picture
            frame_num,
            self.qp, // pic_init_qp
            0,       // num_ref_idx_l0_active_minus1
            0,       // num_ref_idx_l1_active_minus1
            0,       // chroma_qp_index_offset
            0,       // second_chroma_qp_index_offset
            &pic_fields,
        );

        let rpl0: [PictureH264; 32] = std::array::from_fn(|i| {
            match (prev, i) {
                (Some((pid, pidx)), 0) => PictureH264::new(pid, pidx, 0x8 /* SHORT_TERM_REFERENCE */, 0, 0),
                _ => PictureH264::new(0, 0, 0, 0, 0),
            }
        });
        let slice_param = EncSliceParameterBufferH264::new(
            0,                            // macroblock_address
            nmb,                          // num_macroblocks
            0,                            // macroblock_info (VA_INVALID_ID: driver VME)
            if is_idr { 7 } else { 5 },   // slice_type (I=7, P=5)
            0,                            // pic_parameter_set_id
            if is_idr { 1 } else { 0 },   // idr_pic_id
            poc_lsb,                      // pic_order_cnt_lsb
            0,                            // delta_pic_order_cnt_bottom
            [0; 2],                       // delta_pic_order_cnt
            0,                            // direct_spatial_mv_pred_flag
            0,                            // num_ref_idx_active_override_flag
            0,                            // num_ref_idx_l0_active_minus1
            0,                            // num_ref_idx_l1_active_minus1
            rpl0,                         // ref_pic_list_0
            std::array::from_fn(|_| PictureH264::new(0, 0, 0, 0, 0)), // ref_pic_list_1
            0,                            // luma_log2_weight_denom
            0,                            // chroma_log2_weight_denom
            0,                            // luma_weight_l0_flag
            [0i16; 32],                   // luma_weight_l0
            [0i16; 32],                   // luma_offset_l0
            0,                            // chroma_weight_l0_flag
            [[0i16; 2]; 32],              // chroma_weight_l0
            [[0i16; 2]; 32],              // chroma_offset_l0
            0,                            // luma_weight_l1_flag
            [0i16; 32],                   // luma_weight_l1
            [0i16; 32],                   // luma_offset_l1
            0,                            // chroma_weight_l1_flag
            [[0i16; 2]; 32],              // chroma_weight_l1
            [[0i16; 2]; 32],              // chroma_offset_l1
            0,                            // cabac_init_idc
            0,                            // slice_qp_delta
            0,                            // disable_deblocking_filter_idc
            0,                            // slice_alpha_c0_offset_div2
            0,                            // slice_beta_offset_div2
        );

        let (slh_bytes, slh_bits) = h264::make_slice_hdr(is_idr, self.frame_index, poc_lsb as u32, 1);
        let slh_param = EncPackedHeaderParameter::new(
            // H264_Slice == Slice in current VA API. has_emulation_bytes=0:
            // the driver inserts EPB and appends rbsp_slice_trailing_bits.
            EncPackedHeaderType::Slice,
            slh_bits,
            false,
        );

        let seq_buf = self.seq_buffer();
        let (sps_hdr, sps_data) = self.sps_buffers();
        let (pps_hdr, pps_data) = self.pps_buffers();
        let pic_buf = self
            .context
            .create_buffer(BufferType::EncPictureParameter(
                libva::buffer::EncPictureParameter::H264(pic_param),
            ))
            .map_err(|e| Error::VaApi(format!("picture param buffer: {}", e)))?;
        let slice_buf = self
            .context
            .create_buffer(BufferType::EncSliceParameter(
                libva::buffer::EncSliceParameter::H264(slice_param),
            ))
            .map_err(|e| Error::VaApi(format!("slice param buffer: {}", e)))?;
        let slh_hdr = self
            .context
            .create_buffer(BufferType::EncPackedHeaderParameter(slh_param))
            .map_err(|e| Error::VaApi(format!("slice hdr param buffer: {}", e)))?;
        let slh_data = self
            .context
            .create_buffer(BufferType::EncPackedHeaderData(slh_bytes))
            .map_err(|e| Error::VaApi(format!("slice hdr data buffer: {}", e)))?;

        // 3. Render. Order matters: iHD processes render buffers sequentially
        // and must see the packed slice header BEFORE the slice parameter
        // buffer (sets bHavePackedSliceHdr), matching the C probe layout:
        // seq, packed SPS (param+data), packed PPS (param+data),
        // packed slice hdr (param+data), picture params, slice params.
        let mut picture = Picture::new(timestamp as u64, Rc::clone(&self.context), &self.surfaces[idx]);
        picture.add_buffer(seq_buf);
        picture.add_buffer(sps_hdr);
        picture.add_buffer(sps_data);
        picture.add_buffer(pps_hdr);
        picture.add_buffer(pps_data);
        picture.add_buffer(slh_hdr);
        picture.add_buffer(slh_data);
        picture.add_buffer(pic_buf);
        picture.add_buffer(slice_buf);
        picture
            .begin()
            .and_then(|p| p.render())
            .and_then(|p| p.end())
            .map_err(|e| Error::VaApi(format!("render: {}", e)))?;

        // 4. 不立即 sync：先把 surface/coded buffer 挂起，让下一帧的
        //    upload/参数准备和本帧 GPU 编码重叠；超过深度再取最老的一帧。
        self.pending.push_back(PendingFrame {
            surface_idx: idx,
            coded,
            frame_index: self.frame_index,
            timestamp,
            is_idr,
            poc_lsb,
        });
        self.frame_index += 1;
        let mut out = Vec::new();
        if self.pending.len() > MAX_PENDING {
            out.push(self.drain_one()?);
        }
        Ok(out)
    }

}

impl VaapiEncoder {
    /// sync 最老的 pending 帧并读出 Annex B。
    fn drain_one(&mut self) -> Result<EncodedFrame, Error> {
        let pending = self
            .pending
            .pop_front()
            .ok_or_else(|| Error::InvalidState("no pending frame".into()))?;
        self.surfaces[pending.surface_idx]
            .sync()
            .map_err(|e| Error::VaApi(format!("sync: {}", e)))?;
        let data = Self::read_coded(&pending.coded)?;
        self.coded_pool.push(pending.coded);
        Ok(EncodedFrame {
            frame_index: pending.frame_index,
            timestamp: pending.timestamp,
            dts: pending.timestamp,
            data,
            is_idr: pending.is_idr,
            kind: if pending.is_idr {
                FrameKind::I
            } else {
                FrameKind::P
            },
            poc: i32::from(pending.poc_lsb),
        })
    }

    /// 当前流水线里尚未取出的帧数。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// 创建 VideoProc（VPP）转换上下文；驱动不支持时为 None。
fn create_vpp(display: &Rc<Display>, width: u32, height: u32) -> Option<Vpp> {
    let profile = VAProfile::VAProfileNone;
    let entrypoints = display.query_config_entrypoints(profile).ok()?;
    if !entrypoints.contains(&VAEntrypoint::VAEntrypointVideoProc) {
        return None;
    }
    let dpy = display.handle();
    let mut attrs = [VAConfigAttrib {
        type_: VAConfigAttribType::VAConfigAttribRTFormat,
        value: 1, // VA_RT_FORMAT_YUV420（NV12 输出）
    }];
    let mut config: libva::VAConfigID = 0;
    let mut context: libva::VAContextID = 0;
    // SAFETY：attrs/config/context 都是有效的栈对象。
    unsafe {
        if va_check_log(
            libva::vaCreateConfig(
                dpy,
                profile,
                VAEntrypoint::VAEntrypointVideoProc,
                attrs.as_mut_ptr(),
                attrs.len() as i32,
                &mut config,
            ),
            "vaCreateConfig(VideoProc)",
        )
        .is_err()
        {
            return None;
        }
        if va_check_log(
            libva::vaCreateContext(
                dpy,
                config,
                width as i32,
                height as i32,
                0,
                std::ptr::null_mut(),
                0,
                &mut context,
            ),
            "vaCreateContext(VideoProc)",
        )
        .is_err()
        {
            libva::vaDestroyConfig(dpy, config);
            return None;
        }
    }
    log::info!("VA-API VPP ready ({width}x{height})");
    Some(Vpp {
        display: Rc::clone(display),
        config,
        context,
    })
}

/// 把 VAStatus 转成 Result；失败时记录一条 debug 日志。
fn va_check_log(status: libva::VAStatus, what: &str) -> Result<(), ()> {
    if status as u32 == libva::VA_STATUS_SUCCESS {
        Ok(())
    } else {
        log::debug!("{what} failed: VA status {status}");
        Err(())
    }
}

fn vpp_check(status: libva::VAStatus, what: &str) -> Result<(), Error> {
    if status as u32 == libva::VA_STATUS_SUCCESS {
        Ok(())
    } else {
        Err(Error::VaApi(format!("{what}: VA status {status}")))
    }
}
