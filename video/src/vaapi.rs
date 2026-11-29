//! VA-API H.264 硬件编码后端。
//!
//! VA-API 的 libva 对象包含 `Rc`，不能跨线程移动；这里每个窗口起一个
//! 专属编码线程，主路径只通过 channel 发送 NV12 和等待结果。
//!
//! H.264 编码要求 16 对齐；不足的部分补黑边，`EncodedPacket` 仍报告
//! 原始（偶数）尺寸，client 解码后按 FrameMeta 裁掉补边。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;

use vacc_core::encoder::Encoder as _;
use vacc_core::encoder::{EncoderConfig as VaccConfig, InputFrame};
use vacc_vaapi_encode::{VaapiEncoder as VaccVaapiEncoder, VaapiEncoderDevice};

use crate::convert::{even_dimensions, frame_to_nv12_padded_into};
use crate::{Backend, EncodeFrame, EncodeOutput, EncodedPacket, EncoderConfig, VideoEncoder};
#[cfg(unix)]
use crate::DmaBufFrame;

/// 每 `INTRA_PERIOD` 帧插入 IDR；与 OpenH264 后端保持一致。
const INTRA_PERIOD: u32 = 120;
/// vacc VA-API 后端只支持 CQP；先固定 QP，后续可扩展码率控制。
const QP: u8 = 26;

pub(crate) struct VaapiEncoder {
    tx: mpsc::Sender<Job>,
    /// 复用的编码结果 channel；每帧只 clone 发送端，避免新建 sync_channel。
    reply_tx: mpsc::SyncSender<EncodeReply>,
    reply_rx: mpsc::Receiver<EncodeReply>,
    width: u32,
    height: u32,
    padded: (u32, u32),
    /// 复用的 padded NV12 buffer，避免每帧分配/缺页。
    buffers: Vec<(Vec<u8>, Vec<u8>)>,
    /// 编码线程里尚未取出的帧数。
    pending: Arc<AtomicUsize>,
    /// 驱动是否支持 VPP，可走 dmabuf 零拷贝。
    dmabuf: bool,
    failed: bool,
}

/// 编码结果 + 归还的 y/uv buffer。
type EncodeReply = (Result<EncodeOutput, String>, Vec<u8>, Vec<u8>);

enum Job {
    Encode {
        y: Vec<u8>,
        uv: Vec<u8>,
        padded: (u32, u32),
        serial: u64,
        prepare_us: u64,
        reply: mpsc::SyncSender<EncodeReply>,
    },
    /// P3：导入 dmabuf 后经 VPP 编码。
    #[cfg(unix)]
    EncodeDmabuf {
        dmabuf: Arc<DmaBufFrame>,
        serial: u64,
        reply: mpsc::SyncSender<EncodeReply>,
    },
    /// 排空流水线；没有 y/uv buffer 需要归还。
    Flush {
        reply: mpsc::SyncSender<Result<Vec<EncodedPacket>, String>>,
    },
}

/// auto 探测：打开 VA display 并检查 H.264 Main slice encode。
pub(crate) fn available() -> bool {
    match VaapiEncoderDevice::new() {
        Ok(device) => device.supports_h264_encode(),
        Err(error) => {
            tracing::warn!(%error, "VA-API unavailable");
            false
        }
    }
}

/// P3 能力探测：驱动是否支持 VPP，可走 dmabuf 零拷贝。
///
/// 打开一次 VA display 并创建一个最小编码器（`open_on` 会同时探测
/// VideoProc），结果缓存，后续调用不再打开设备。
pub(crate) fn dmabuf_available() -> bool {
    use std::sync::OnceLock;

    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let device = match VaapiEncoderDevice::new() {
            Ok(device) => device,
            Err(error) => {
                tracing::debug!(%error, "dmabuf probe: no VA-API device");
                return false;
            }
        };
        let display = device.display().clone();
        let config = VaccConfig {
            width: 64,
            height: 64,
            fps_num: 30,
            fps_den: 1,
            qp: QP,
            intra_period: INTRA_PERIOD,
            max_ref_frames: 1,
            ..Default::default()
        };
        let available = VaccVaapiEncoder::open_on(&display, &config)
            .map(|encoder| encoder.supports_vpp())
            .unwrap_or(false);
        tracing::info!(available, "dmabuf zero-copy probe");
        available
    })
}

impl VaapiEncoder {
    pub(crate) fn new(config: EncoderConfig) -> Option<Self> {
        let width = config.width;
        let height = config.height;
        // 必须和 encode() 使用同一套 even→padded 尺寸：奇数窗口
        // （例如 3888x2177）如果这里直接从原始尺寸补 16，会和提交的
        // 3888x2176 不匹配，VA-API 报 invalid state 后整条链路回退软编。
        let (even_width, even_height) = even_dimensions(width, height);
        let (padded_width, padded_height) = padded_dimensions(even_width, even_height);
        if padded_width == 0 || padded_height == 0 {
            return None;
        }
        let fps = i64::from(config.fps.max(1));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<bool>>(1);
        let (tx, rx) = mpsc::channel::<Job>();
        let pending = Arc::new(AtomicUsize::new(0));
        let worker_pending = Arc::clone(&pending);

        let spawned = thread::Builder::new()
            .name(format!("litway-vaapi-{width}x{height}"))
            .spawn(move || {
                let pending = worker_pending;
                let vacc_config = VaccConfig {
                    width: padded_width,
                    height: padded_height,
                    fps_num: fps as u32,
                    fps_den: 1,
                    qp: QP,
                    intra_period: INTRA_PERIOD,
                    max_ref_frames: 1,
                    ..Default::default()
                };
                let mut device = match VaapiEncoderDevice::new() {
                    Ok(device) => device,
                    Err(error) => {
                        tracing::warn!(%error, width, height, "failed to open VA-API device");
                        let _ = ready_tx.send(None);
                        return;
                    }
                };
                let mut display = device.display().clone();
                let mut encoder = match open_encoder(&display, &vacc_config) {
                    Ok(encoder) => encoder,
                    Err(error) => {
                        tracing::warn!(%error, width, height, "failed to create VA-API encoder");
                        let _ = ready_tx.send(None);
                        return;
                    }
                };
                // VPP 可用才启用 dmabuf 直连。
                let dmabuf_capable = encoder.supports_vpp();
                let _ = ready_tx.send(Some(dmabuf_capable));
                // serial -> prepare_us；输出可能对应更早提交的帧。
                let mut inflight: HashMap<u64, u64> = HashMap::new();
                while let Ok(job) = rx.recv() {
                    match job {
                        Job::Encode {
                            y,
                            uv,
                            padded,
                            serial,
                            prepare_us,
                            reply,
                        } => {
                            inflight.insert(serial, prepare_us);
                            let frame = InputFrame::packed(padded.0, padded.1, &y, &uv);
                            let started = Instant::now();
                            let mut result = encoder.encode(&frame, serial as i64);
                            if let Err(error) = &result {
                                // iHD 在连续编码约 110 帧后会偶发 internal
                                // encoding error；重建 session 后从 IDR 继续。
                                tracing::warn!(%error, "VA-API encode failed; recreating encoder");
                                match recreate_encoder(&mut device, &mut display, &vacc_config) {
                                    Ok(fresh) => {
                                        encoder = fresh;
                                        inflight.clear();
                                        result = encoder.encode(&frame, serial as i64);
                                    }
                                    Err(error) => {
                                        pending.store(0, Ordering::Release);
                                        let _ = reply.send((Err(error), y, uv));
                                        continue;
                                    }
                                }
                            }
                            let output = match result {
                                Ok(mut aus) => match aus.pop() {
                                    Some(au) => {
                                        let serial = au.timestamp as u64;
                                        EncodeOutput::Frame(EncodedPacket {
                                            width,
                                            height,
                                            data: au.data,
                                            keyframe: au.is_idr,
                                            serial,
                                            prepare_us: inflight.remove(&serial).unwrap_or(0),
                                            submit_us: started.elapsed().as_micros() as u64,
                                        })
                                    }
                                    None => EncodeOutput::Queued,
                                },
                                Err(error) => {
                                    pending.store(0, Ordering::Release);
                                    let _ = reply.send((Err(error.to_string()), y, uv));
                                    continue;
                                }
                            };
                            pending.store(encoder.pending_len(), Ordering::Release);
                            let _ = reply.send((Ok(output), y, uv));
                        }
                        #[cfg(unix)]
                        Job::EncodeDmabuf {
                            dmabuf,
                            serial,
                            reply,
                        } => {
                            inflight.insert(serial, 0);
                            let started = Instant::now();
                            let mut result = import_and_encode(&display, &mut encoder, &dmabuf, serial);
                            if let Err(error) = &result {
                                // 与 CPU 路径一致：iHD 偶发 internal error 时重建
                                // 后重试一次。
                                tracing::warn!(%error, "VA-API dmabuf encode failed; recreating encoder");
                                match recreate_encoder(&mut device, &mut display, &vacc_config) {
                                    Ok(fresh) => {
                                        encoder = fresh;
                                        inflight.clear();
                                        inflight.insert(serial, 0);
                                        result =
                                            import_and_encode(&display, &mut encoder, &dmabuf, serial);
                                    }
                                    Err(error) => {
                                        pending.store(0, Ordering::Release);
                                        let _ = reply.send((Err(error), Vec::new(), Vec::new()));
                                        continue;
                                    }
                                }
                            }
                            let output = match result {
                                Ok(mut aus) => match aus.pop() {
                                    Some(au) => {
                                        let serial = au.timestamp as u64;
                                        EncodeOutput::Frame(EncodedPacket {
                                            width,
                                            height,
                                            data: au.data,
                                            keyframe: au.is_idr,
                                            serial,
                                            prepare_us: inflight.remove(&serial).unwrap_or(0),
                                            submit_us: started.elapsed().as_micros() as u64,
                                        })
                                    }
                                    None => EncodeOutput::Queued,
                                },
                                Err(error) => {
                                    pending.store(0, Ordering::Release);
                                    let _ = reply.send((
                                        Err(error.to_string()),
                                        Vec::new(),
                                        Vec::new(),
                                    ));
                                    continue;
                                }
                            };
                            pending.store(encoder.pending_len(), Ordering::Release);
                            let _ = reply.send((Ok(output), Vec::new(), Vec::new()));
                        }
                        Job::Flush { reply } => {
                            let started = Instant::now();
                            match encoder.flush() {
                                Ok(frames) => {
                                    let count = frames.len().max(1) as u64;
                                    let submit_us = started.elapsed().as_micros() as u64 / count;
                                    let packets = frames
                                        .into_iter()
                                        .map(|au| {
                                            let serial = au.timestamp as u64;
                                            EncodedPacket {
                                                width,
                                                height,
                                                data: au.data,
                                                keyframe: au.is_idr,
                                                serial,
                                                prepare_us: inflight.remove(&serial).unwrap_or(0),
                                                submit_us,
                                            }
                                        })
                                        .collect();
                                    pending.store(encoder.pending_len(), Ordering::Release);
                                    let _ = reply.send(Ok(packets));
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(error.to_string()));
                                }
                            }
                        }
                    }
                }
            });

        if let Err(error) = spawned {
            tracing::warn!(%error, "failed to spawn VA-API encoder thread");
            return None;
        }
        match ready_rx.recv() {
            Ok(Some(dmabuf)) => {
                tracing::info!(
                    backend = "vaapi",
                    width,
                    height,
                    dmabuf,
                    "video encoder ready"
                );
                let y_len = (padded_width * padded_height) as usize;
                let uv_len = y_len / 2;
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                Some(Self {
                    tx,
                    reply_tx,
                    reply_rx,
                    width,
                    height,
                    padded: (padded_width, padded_height),
                    buffers: vec![(vec![0u8; y_len], vec![0u8; uv_len])],
                    pending,
                    dmabuf,
                    failed: false,
                })
            }
            _ => None,
        }
    }

    /// P3：把 dmabuf 送进编码线程导入 + VPP；没有 CPU 像素参与。
    #[cfg(unix)]
    fn encode_dmabuf(&mut self, dmabuf: Arc<DmaBufFrame>, window: u64, serial: u64) -> EncodeOutput {
        if !self.dmabuf {
            tracing::debug!("dmabuf frame on non-VPP VA-API encoder; skipped");
            return EncodeOutput::Skipped;
        }
        let span = tracing::trace_span!(
            target: "litway.trace",
            "server_encode",
            backend = "vaapi",
            dmabuf = true,
            window,
            serial
        );
        let _guard = span.enter();
        let reply_tx = self.reply_tx.clone();
        if let Err(error) = self.tx.send(Job::EncodeDmabuf {
            dmabuf,
            serial,
            reply: reply_tx,
        }) {
            drop(error.0);
            tracing::warn!("VA-API encoder thread stopped");
            self.failed = true;
            return EncodeOutput::Skipped;
        }
        match self.reply_rx.recv() {
            Ok((Ok(output), _, _)) => output,
            Ok((Err(error), _, _)) => {
                // 单帧导入/转换失败不回退软编：窗口下一帧继续尝试。
                tracing::warn!(%error, "VA-API dmabuf encode failed");
                EncodeOutput::Skipped
            }
            Err(_) => {
                tracing::warn!("VA-API encoder thread exited");
                self.failed = true;
                EncodeOutput::Skipped
            }
        }
    }
}

impl VideoEncoder for VaapiEncoder {
    fn backend(&self) -> Backend {
        Backend::Vaapi
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn healthy(&self) -> bool {
        !self.failed
    }

    fn supports_dmabuf(&self) -> bool {
        self.dmabuf
    }

    fn encode(&mut self, frame: EncodeFrame<'_>) -> EncodeOutput {
        if self.failed || (frame.width, frame.height) != (self.width, self.height) {
            return EncodeOutput::Skipped;
        }
        #[cfg(unix)]
        if let Some(dmabuf) = frame.dmabuf.clone() {
            return self.encode_dmabuf(dmabuf, frame.window, frame.serial);
        }
        let prepare_started = std::time::Instant::now();
        let (width, height) = even_dimensions(frame.width, frame.height);
        if width == 0 || height == 0 {
            return EncodeOutput::Skipped;
        }
        let (padded_width, padded_height) = self.padded;
        let (mut y, mut uv) = self.buffers.pop().unwrap_or_else(|| {
            let y_len = (padded_width * padded_height) as usize;
            (vec![0u8; y_len], vec![0u8; y_len / 2])
        });
        {
            let span = tracing::trace_span!(
                target: "litway.trace",
                "server_convert",
                backend = "vaapi",
                window = frame.window,
                serial = frame.serial,
                width = frame.width,
                height = frame.height
            );
            let _guard = span.enter();
            if !frame_to_nv12_padded_into(
                frame.pixels,
                frame.format,
                frame.width,
                frame.height,
                width,
                height,
                padded_width,
                padded_height,
                &mut y,
                &mut uv,
            ) {
                tracing::warn!(
                    width = frame.width,
                    height = frame.height,
                    ?frame.format,
                    pixels = frame.pixels.len(),
                    "invalid VA-API h264 input"
                );
                self.buffers.push((y, uv));
                return EncodeOutput::Skipped;
            }
        }
        let prepare_us = prepare_started.elapsed().as_micros() as u64;
        let span = tracing::trace_span!(
            target: "litway.trace",
            "server_encode",
            backend = "vaapi",
            window = frame.window,
            serial = frame.serial,
            width,
            height
        );
        let _guard = span.enter();

        let job = Job::Encode {
            y,
            uv,
            padded: (padded_width, padded_height),
            serial: frame.serial,
            prepare_us,
            reply: self.reply_tx.clone(),
        };
        if let Err(error) = self.tx.send(job) {
            let Job::Encode { y, uv, .. } = error.0 else {
                unreachable!("sent an Encode job");
            };
            self.buffers.push((y, uv));
            tracing::warn!("VA-API encoder thread stopped");
            self.failed = true;
            return EncodeOutput::Skipped;
        }
        match self.reply_rx.recv() {
            Ok((Ok(output), y, uv)) => {
                self.buffers.push((y, uv));
                output
            }
            Ok((Err(error), y, uv)) => {
                self.buffers.push((y, uv));
                tracing::warn!(%error, "VA-API encode failed");
                self.failed = true;
                EncodeOutput::Skipped
            }
            Err(_) => {
                tracing::warn!("VA-API encoder thread exited");
                self.failed = true;
                EncodeOutput::Skipped
            }
        }
    }

    fn flush(&mut self) -> Vec<EncodedPacket> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self.tx.send(Job::Flush { reply: reply_tx }).is_err() {
            return Vec::new();
        }
        match reply_rx.recv() {
            Ok(Ok(packets)) => packets,
            Ok(Err(error)) => {
                tracing::warn!(%error, "VA-API flush failed");
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }

    fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }
}

fn open_encoder(
    display: &std::rc::Rc<libva::Display>,
    config: &VaccConfig,
) -> Result<VaccVaapiEncoder, String> {
    VaccVaapiEncoder::open_on(display, config).map_err(|error| error.to_string())
}

/// iHD 报 internal encoding error 后重建编码器。
///
/// 必须换一个新的 VADisplay：实测在同一个 display 上重建后，编码器仍会
/// 每隔一个 GOP 产出损坏的 IDR（openh264 报 `dsDepLayerLost`），client
/// 卡住直到下一个 IDR。换 device/display 后码流恢复正常。
fn recreate_encoder(
    device: &mut VaapiEncoderDevice,
    display: &mut std::rc::Rc<libva::Display>,
    config: &VaccConfig,
) -> Result<VaccVaapiEncoder, String> {
    let fresh = VaapiEncoderDevice::new().map_err(|error| error.to_string())?;
    *display = fresh.display().clone();
    *device = fresh;
    open_encoder(display, config)
}

/// P3：导入 dmabuf 后交给 VPP 编码。导入的 surface 由 VPP sync 后释放。
#[cfg(unix)]
fn import_and_encode(
    display: &std::rc::Rc<libva::Display>,
    encoder: &mut VaccVaapiEncoder,
    dmabuf: &DmaBufFrame,
    serial: u64,
) -> Result<Vec<vacc_core::encoder::EncodedFrame>, String> {
    let surface = import_dmabuf(display, dmabuf)?;
    encoder
        .encode_va_surface(surface, serial as i64)
        .map_err(|error| error.to_string())
}

/// dma-buf 导入所用的 descriptor：DRM_PRIME_2 或 legacy DRM_PRIME。
#[cfg(unix)]
enum ImportedDescriptor {
    Prime(Box<libva::VADRMPRIMESurfaceDescriptor>),
    Legacy {
        _buffers: Box<[usize; 1]>,
        raw: Box<libva::VASurfaceAttribExternalBuffers>,
    },
}

#[cfg(unix)]
impl libva::SurfaceMemoryDescriptor for ImportedDescriptor {
    fn add_attrs(
        &mut self,
        attrs: &mut Vec<libva::VASurfaceAttrib>,
    ) -> Option<Box<dyn std::any::Any>> {
        match self {
            Self::Prime(desc) => {
                attrs.push(libva::VASurfaceAttrib::new_memory_type(
                    libva::MemoryType::DrmPrime2,
                ));
                attrs.push(libva::VASurfaceAttrib::new_buffer_descriptor(
                    desc.as_mut(),
                ));
            }
            Self::Legacy { raw, .. } => {
                attrs.push(libva::VASurfaceAttrib {
                    type_: libva::VASurfaceAttribType::VASurfaceAttribMemoryType,
                    flags: libva::VA_SURFACE_ATTRIB_SETTABLE,
                    value: (libva::VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME as i32).into(),
                });
                attrs.push(libva::VASurfaceAttrib::new_buffer_descriptor(
                    raw.as_mut(),
                ));
            }
        }
        // descriptor 由 self 持有，Surface 会保存它直到 surface 销毁。
        None
    }
}

/// 把 `DmaBufFrame` 导入为 VA RGB surface。
///
/// 驱动在 `vaCreateSurfaces` 后会自己持有 dma-buf 引用，且不会关闭传入
/// 的 fd；这里借用 plane fd，函数返回后由调用方继续持有 `DmaBufFrame`
/// 直到 VPP 完成（实际上 surface 已持有资源，提前 drop 也安全）。
#[cfg(unix)]
fn import_dmabuf(
    display: &std::rc::Rc<libva::Display>,
    dmabuf: &DmaBufFrame,
) -> Result<libva::Surface<ImportedDescriptor>, String> {
    use std::os::fd::AsRawFd;

    if dmabuf.planes.is_empty() || dmabuf.planes.len() > 4 {
        return Err(format!("unsupported plane count {}", dmabuf.planes.len()));
    }
    // descriptor 的 surface fourcc 是 VA fourcc，layer 里才是 DRM fourcc。
    let fourcc = va_fourcc(dmabuf.fourcc)
        .ok_or_else(|| format!("unsupported DRM fourcc {:#x}", dmabuf.fourcc))?;
    // SAFETY：C 结构先清零，再逐字段填满有效值。
    let mut desc: libva::VADRMPRIMESurfaceDescriptor = unsafe { std::mem::zeroed() };
    desc.fourcc = fourcc;
    desc.width = dmabuf.width;
    desc.height = dmabuf.height;
    desc.num_objects = dmabuf.planes.len() as u32;
    desc.num_layers = 1;
    // 每个 plane 只做一次 dup+seek；单 plane 路径下面还会再用到同一结果。
    let sizes = dmabuf
        .planes
        .iter()
        .map(|plane| plane_size(plane, dmabuf.height))
        .collect::<Result<Vec<_>, String>>()?;
    for (index, plane) in dmabuf.planes.iter().enumerate() {
        desc.objects[index].fd = plane.fd.as_raw_fd();
        desc.objects[index].size = sizes[index];
        desc.objects[index].drm_format_modifier = plane.modifier;
        desc.layers[0].object_index[index] = index as u32;
        desc.layers[0].offset[index] = plane.offset;
        desc.layers[0].pitch[index] = plane.stride;
    }
    desc.layers[0].drm_format = dmabuf.fourcc;
    desc.layers[0].num_planes = dmabuf.planes.len() as u32;
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        tracing::debug!(
            fourcc = format_args!("{:#x}", dmabuf.fourcc),
            modifier = format_args!("{:#x}", dmabuf.planes[0].modifier),
            planes = dmabuf.planes.len(),
            width = dmabuf.width,
            height = dmabuf.height,
            stride = dmabuf.planes[0].stride,
            "import dmabuf"
        );
    });

    // 单 plane 线性 buffer 走 legacy DRM_PRIME：少一层 modifier 解析，
    // 对系统内存 dmabuf（udmabuf）实测通道正确。
    if dmabuf.planes.len() == 1 && dmabuf.planes[0].modifier == 0 {
        let plane = &dmabuf.planes[0];
        let mut buffers = Box::new([plane.fd.as_raw_fd() as usize]);
        let raw = Box::new(libva::VASurfaceAttribExternalBuffers {
            pixel_format: fourcc,
            width: dmabuf.width,
            height: dmabuf.height,
            data_size: sizes[0],
            num_planes: 1,
            pitches: [plane.stride, 0, 0, 0],
            offsets: [plane.offset, 0, 0, 0],
            buffers: buffers.as_mut_ptr(),
            num_buffers: 1,
            flags: 0,
            private_data: std::ptr::null_mut(),
        });
        return display
            .create_surfaces::<ImportedDescriptor>(
                libva::VA_RT_FORMAT_RGB32,
                Some(fourcc),
                dmabuf.width,
                dmabuf.height,
                None,
                vec![ImportedDescriptor::Legacy { _buffers: buffers, raw }],
            )
            .map_err(|error| format!("vaCreateSurfaces(DRM_PRIME): {error}"))?
            .pop()
            .ok_or_else(|| "vaCreateSurfaces returned no surface".to_string());
    }

    display
        .create_surfaces::<ImportedDescriptor>(
            libva::VA_RT_FORMAT_RGB32,
            Some(fourcc),
            dmabuf.width,
            dmabuf.height,
            None,
            vec![ImportedDescriptor::Prime(Box::new(desc))],
        )
        .map_err(|error| format!("vaCreateSurfaces(DRM_PRIME_2): {error}"))?
        .pop()
        .ok_or_else(|| "vaCreateSurfaces returned no surface".to_string())
}

/// DRM fourcc → VA fourcc（descriptor 的 surface fourcc 用 VA 命名）。
#[cfg(unix)]
fn va_fourcc(drm_fourcc: u32) -> Option<u32> {
    const DRM_ARGB8888: u32 = 0x3432_5241; // 'AR24'：内存 B,G,R,A
    const DRM_XRGB8888: u32 = 0x3432_5258;
    const DRM_ABGR8888: u32 = 0x3432_4241;
    const DRM_XBGR8888: u32 = 0x3432_4258;
    match drm_fourcc {
        // X 与 A 在内存里都只是第 4 字节，颜色通道顺序相同。
        DRM_ARGB8888 | DRM_XRGB8888 => Some(libva::VA_FOURCC_BGRA),
        DRM_ABGR8888 | DRM_XBGR8888 => Some(libva::VA_FOURCC_RGBA),
        _ => None,
    }
}

/// dma-buf 对象大小；`lseek(SEEK_END)` 不可用时退回 stride × height。
#[cfg(unix)]
fn plane_size(plane: &crate::DmaBufPlane, height: u32) -> Result<u32, String> {
    use std::io::{Seek, SeekFrom};

    let file = std::fs::File::from(plane.fd.try_clone().map_err(|error| error.to_string())?);
    let seeked = {
        let mut file = file;
        file.seek(SeekFrom::End(0)).unwrap_or(0)
    };
    let fallback = u64::from(plane.stride) * u64::from(height);
    u32::try_from(seeked.max(fallback)).map_err(|_| "dmabuf larger than 4GiB".to_string())
}

fn padded_dimensions(width: u32, height: u32) -> (u32, u32) {
    (width.div_ceil(16) * 16, height.div_ceil(16) * 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_one, new_encoder, BackendChoice};

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn creates_encoder_on_supported_device() {
        let encoder = new_encoder(EncoderConfig::new(
            320,
            240,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vaapi);
    }

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn encodes_decodable_h264() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (320u32, 240u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vaapi);

        let mut decoder = Decoder::new().expect("openh264 decoder");
        let mut decoded = 0;
        for n in 0..3u32 {
            let pixels = test_pixels(width, height, n);
            let packet = encode_one(
                encoder.as_mut(),
                EncodeFrame::cpu(width, height, &pixels, litway_protocol::PixelFormat::Argb8888, 0, 0),
            )
            .expect("packet");
            assert_eq!((packet.width, packet.height), (width, height));
            assert!(packet.data.starts_with(&[0, 0, 1]));
            if let Some(frame) = decoder.decode(&packet.data).expect("decode") {
                assert_eq!(frame.dimensions(), (width as usize, height as usize));
                decoded += 1;
            }
        }
        assert!(decoded > 0, "no packet decoded");
    }

    /// 1080p 不是 16 对齐；编码器补到 1088，码流解码为 1088，
    /// 但发送尺寸仍是 1080，由 client 裁剪。
    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn pads_unaligned_dimensions() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (318u32, 238u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        let pixels = test_pixels(width, height, 0);
        let packet = encode_one(
            encoder.as_mut(),
            EncodeFrame::cpu(width, height, &pixels, litway_protocol::PixelFormat::Argb8888, 0, 0),
        )
        .expect("packet");
        assert_eq!((packet.width, packet.height), (width, height));
        let mut decoder = Decoder::new().expect("openh264 decoder");
        let frame = decoder
            .decode(&packet.data)
            .expect("decode")
            .expect("decoded frame");
        assert_eq!(frame.dimensions(), (320, 240), "padded decode size");
    }

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn pipelines_frames_with_deferred_sync() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        let pixels0 = test_pixels(width, height, 0);
        let first = encoder.encode(EncodeFrame::cpu(
            width,
            height,
            &pixels0,
            litway_protocol::PixelFormat::Argb8888,
            1,
            11,
        ));
        assert!(matches!(first, EncodeOutput::Queued), "first frame queued");

        let pixels1 = test_pixels(width, height, 1);
        let second = encoder.encode(EncodeFrame::cpu(
            width,
            height,
            &pixels1,
            litway_protocol::PixelFormat::Argb8888,
            1,
            12,
        ));
        let EncodeOutput::Frame(packet) = second else {
            panic!("second encode should drain frame 11");
        };
        assert_eq!(packet.serial, 11);

        let rest = encoder.flush();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].serial, 12);
    }

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn recovers_from_long_run_driver_error() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        let mut packets = 0;
        let mut keyframes = 0;
        for n in 0..250u32 {
            let pixels = test_pixels(width, height, n);
            if let Some(packet) = encode_one(
                encoder.as_mut(),
                EncodeFrame::cpu(width, height, &pixels, litway_protocol::PixelFormat::Argb8888, 0, 0),
            ) {
                packets += 1;
                keyframes += u32::from(packet.keyframe);
            }
        }
        assert!(packets >= 240, "only {packets} packets");
        assert!(
            keyframes >= 2,
            "expected initial + recovery IDR, got {keyframes}"
        );
    }

    /// 奇数窗口会被裁到偶数再补 16；encoder 和提交尺寸必须一致。
    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn handles_odd_dimensions_without_fallback() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (319u32, 239u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vaapi);
        let pixels = test_pixels(width, height, 0);
        let packet = encode_one(
            encoder.as_mut(),
            EncodeFrame::cpu(width, height, &pixels, litway_protocol::PixelFormat::Argb8888, 1, 0),
        )
        .expect("packet");
        // 对外仍报告原始尺寸；client 解码后裁剪补边。
        assert_eq!((packet.width, packet.height), (319, 239));
        let mut decoder = Decoder::new().expect("openh264 decoder");
        let frame = decoder
            .decode(&packet.data)
            .expect("decode")
            .expect("decoded frame");
        assert_eq!(frame.dimensions(), (320, 240));
    }

    /// P3 可行性探针：VA-API VPP 把 BGRA surface 转成 NV12。
    ///
    /// 不接 compositor dmabuf，只验证 iHD 的 VideoProc 能完成
    /// RGB32 → NV12 格式转换；这是 P3 VPP 方案的前提。
    #[test]
    #[ignore = "需要 VA-API VideoProc 设备"]
    fn vpp_converts_bgra_to_nv12() {
        use std::ffi::c_void;
        use std::ptr;

        // vacc-libva 0.1.0 未导出 VAProcColorStandardType，BT.709 的值是 2。
        const VA_PROC_COLOR_STANDARD_BT709: u32 = 2;

        unsafe fn check(status: libva::VAStatus, what: &str) {
            assert_eq!(
                status as u32,
                libva::VA_STATUS_SUCCESS,
                "{what} failed: status {status}"
            );
        }

        // 探针直接调用 libva 的 unsafe API，整体包在一个 unsafe 块里。
        unsafe {
            let (width, height) = (64u32, 64u32);
            let device = VaapiEncoderDevice::new().expect("VA device");
            let display = device.display().clone();
            let dpy = display.handle();
            let rgb = display
                .create_surfaces(
                    libva::VA_RT_FORMAT_RGB32,
                    Some(libva::VA_FOURCC_BGRA),
                    width,
                    height,
                    None,
                    vec![(); 1],
                )
                .expect("BGRA surface");
            let nv12 = display
                .create_surfaces(
                    libva::VA_RT_FORMAT_YUV420,
                    Some(libva::VA_FOURCC_NV12),
                    width,
                    height,
                    None,
                    vec![(); 1],
                )
                .expect("NV12 surface");

            // 上传红色 BGRA 到输入 surface。
            let mut rgb_image: libva::VAImage = Default::default();
            check(
                libva::vaDeriveImage(dpy, rgb[0].id(), &mut rgb_image),
                "vaDeriveImage(rgb)",
            );
            let mut mapped: *mut c_void = ptr::null_mut();
            check(
                libva::vaMapBuffer(dpy, rgb_image.buf, &mut mapped),
                "vaMapBuffer(rgb)",
            );
            let rgb_data =
                std::slice::from_raw_parts_mut(mapped as *mut u8, rgb_image.data_size as usize);
            let off = rgb_image.offsets[0] as usize;
            let pitch = rgb_image.pitches[0] as usize;
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let i = off + y * pitch + x * 4;
                    rgb_data[i] = 0;
                    rgb_data[i + 1] = 0;
                    rgb_data[i + 2] = 255;
                    rgb_data[i + 3] = 255;
                }
            }
            check(
                libva::vaUnmapBuffer(dpy, rgb_image.buf),
                "vaUnmapBuffer(rgb)",
            );

            let mut config: libva::VAConfigID = 0;
            let mut attrs = [libva::VAConfigAttrib {
                type_: libva::VAConfigAttribType::VAConfigAttribRTFormat,
                value: libva::VA_RT_FORMAT_YUV420,
            }];
            check(
                libva::vaCreateConfig(
                    dpy,
                    libva::VAProfile::VAProfileNone,
                    libva::VAEntrypoint::VAEntrypointVideoProc,
                    attrs.as_mut_ptr(),
                    attrs.len() as i32,
                    &mut config,
                ),
                "vaCreateConfig(VideoProc)",
            );
            let mut context: libva::VAContextID = 0;
            check(
                libva::vaCreateContext(
                    dpy,
                    config,
                    width as i32,
                    height as i32,
                    0,
                    ptr::null_mut(),
                    0,
                    &mut context,
                ),
                "vaCreateContext(VideoProc)",
            );

            let rect = libva::VARectangle {
                x: 0,
                y: 0,
                width: width as u16,
                height: height as u16,
            };
            let mut pipeline = libva::VAProcPipelineParameterBuffer {
                surface: rgb[0].id(),
                surface_region: &rect,
                surface_color_standard: VA_PROC_COLOR_STANDARD_BT709,
                output_region: &rect,
                output_color_standard: VA_PROC_COLOR_STANDARD_BT709,
                ..Default::default()
            };
            let mut pipeline_buf: libva::VABufferID = 0;
            check(
                libva::vaCreateBuffer(
                    dpy,
                    context,
                    libva::VABufferType::VAProcPipelineParameterBufferType,
                    std::mem::size_of::<libva::VAProcPipelineParameterBuffer>() as u32,
                    1,
                    &mut pipeline as *mut _ as *mut c_void,
                    &mut pipeline_buf,
                ),
                "vaCreateBuffer(VPP)",
            );
            check(
                libva::vaBeginPicture(dpy, context, nv12[0].id()),
                "vaBeginPicture(VPP)",
            );
            check(
                libva::vaRenderPicture(dpy, context, &mut pipeline_buf, 1),
                "vaRenderPicture(VPP)",
            );
            check(libva::vaEndPicture(dpy, context), "vaEndPicture(VPP)");
            check(
                libva::vaSyncSurface(dpy, nv12[0].id()),
                "vaSyncSurface(VPP)",
            );

            // 读回 NV12：红色应得到 Y≈63、Cb<128、Cr>128。
            let mut out_image: libva::VAImage = Default::default();
            check(
                libva::vaDeriveImage(dpy, nv12[0].id(), &mut out_image),
                "vaDeriveImage(nv12)",
            );
            let mut out_mapped: *mut c_void = ptr::null_mut();
            check(
                libva::vaMapBuffer(dpy, out_image.buf, &mut out_mapped),
                "vaMapBuffer(nv12)",
            );
            let out =
                std::slice::from_raw_parts_mut(out_mapped as *mut u8, out_image.data_size as usize);
            let y = out[out_image.offsets[0] as usize] as i32;
            let uv_off = out_image.offsets[1] as usize;
            let cb = out[uv_off] as i32;
            let cr = out[uv_off + 1] as i32;
            assert!((40..=120).contains(&y), "red Y={y}");
            assert!(cb < 128, "red Cb={cb}");
            assert!(cr > 128, "red Cr={cr}");
            check(
                libva::vaUnmapBuffer(dpy, out_image.buf),
                "vaUnmapBuffer(nv12)",
            );

            check(
                libva::vaDestroyImage(dpy, out_image.image_id),
                "vaDestroyImage(nv12)",
            );
            check(
                libva::vaDestroyImage(dpy, rgb_image.image_id),
                "vaDestroyImage(rgb)",
            );
            check(
                libva::vaDestroyBuffer(dpy, pipeline_buf),
                "vaDestroyBuffer(VPP)",
            );
            check(
                libva::vaDestroyContext(dpy, context),
                "vaDestroyContext(VPP)",
            );
            check(libva::vaDestroyConfig(dpy, config), "vaDestroyConfig(VPP)");
        }
    }

    /// P3：vendored vacc 的 VPP 路径把 RGB surface 转成 NV12 后编码。
    #[test]
    #[ignore = "需要 VA-API VideoProc 与 H.264 编码设备"]
    fn vpp_encodes_from_rgb_surface() {
        use std::ffi::c_void;
        use std::ptr;

        unsafe fn check(status: libva::VAStatus, what: &str) {
            assert_eq!(
                status as u32,
                libva::VA_STATUS_SUCCESS,
                "{what} failed: status {status}"
            );
        }

        const WIDTH: u32 = 320;
        const HEIGHT: u32 = 240;
        let device = VaapiEncoderDevice::new().expect("VA device");
        let display = device.display().clone();
        let config = VaccConfig {
            width: WIDTH,
            height: HEIGHT,
            fps_num: 30,
            fps_den: 1,
            qp: 26,
            intra_period: 120,
            max_ref_frames: 1,
            ..Default::default()
        };
        let mut encoder = VaccVaapiEncoder::open_on(&display, &config).expect("encoder");
        assert!(encoder.supports_vpp(), "driver lacks VideoProc");

        let mut surfaces = display
            .create_surfaces(
                libva::VA_RT_FORMAT_RGB32,
                Some(libva::VA_FOURCC_BGRA),
                WIDTH,
                HEIGHT,
                None,
                vec![(); 1],
            )
            .expect("RGB surface");
        unsafe {
            let dpy = display.handle();
            let mut image: libva::VAImage = Default::default();
            check(
                libva::vaDeriveImage(dpy, surfaces[0].id(), &mut image),
                "vaDeriveImage(rgb)",
            );
            let mut mapped: *mut c_void = ptr::null_mut();
            check(
                libva::vaMapBuffer(dpy, image.buf, &mut mapped),
                "vaMapBuffer(rgb)",
            );
            let data = std::slice::from_raw_parts_mut(mapped as *mut u8, image.data_size as usize);
            let off = image.offsets[0] as usize;
            let pitch = image.pitches[0] as usize;
            for y in 0..HEIGHT as usize {
                for x in 0..WIDTH as usize {
                    let i = off + y * pitch + x * 4;
                    data[i] = 0;
                    data[i + 1] = 0;
                    data[i + 2] = 255;
                    data[i + 3] = 255;
                }
            }
            check(
                libva::vaUnmapBuffer(dpy, image.buf),
                "vaUnmapBuffer(rgb)",
            );
            check(
                libva::vaDestroyImage(dpy, image.image_id),
                "vaDestroyImage(rgb)",
            );
        }

        let source = surfaces.remove(0);
        // 延迟 sync 流水线：第一帧先排队，flush 时产出。
        let mut aus = encoder.encode_va_surface(source, 11).expect("VPP encode");
        aus.extend(encoder.flush().expect("flush"));
        assert_eq!(aus.len(), 1, "第一帧应输出一个 AU");
        assert!(aus[0].is_idr, "第一帧必须是 IDR");
        assert_eq!(aus[0].timestamp, 11);
        assert!(!aus[0].data.is_empty(), "VPP 编码输出为空");
    }

    /// 用 memfd + `/dev/udmabuf` 造一块填充红色的线性 ARGB dma-buf。
    ///
    /// 返回 udmabuf 的 fd；memfd 在创建后即可关闭（udmabuf 持有引用）。
    #[cfg(target_os = "linux")]
    unsafe fn create_udmabuf(size: u32) -> Option<std::os::fd::OwnedFd> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let control = match std::fs::File::options()
            .read(true)
            .write(true)
            .open("/dev/udmabuf")
        {
            Ok(file) => file,
            Err(error) => {
                eprintln!("open /dev/udmabuf: {error}");
                return None;
            }
        };
        let name = std::ffi::CString::new("litway-vaapi-test").ok()?;
        // SAFETY：name 是有效 C 字符串。
        // udmabuf 要求 memfd 允许 seal，并在导入前阻止 resize。
        let memfd = unsafe {
            libc::memfd_create(
                name.as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if memfd < 0 {
            eprintln!("memfd_create: {}", std::io::Error::last_os_error());
            return None;
        }
        // SAFETY：memfd 由内核返回，所有权转交 OwnedFd。
        let memfd = unsafe { OwnedFd::from_raw_fd(memfd) };
        // SAFETY：fd 有效。
        if unsafe { libc::ftruncate(memfd.as_raw_fd(), i64::from(size)) } != 0 {
            eprintln!("ftruncate: {}", std::io::Error::last_os_error());
            return None;
        }
        // 填红色：内存布局 B,G,R,A。
        // SAFETY：mmap 长度与 ftruncate 一致。
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memfd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return None;
        }
        // SAFETY：mapped 指向 size 字节的可写映射。
        unsafe {
            let data = std::slice::from_raw_parts_mut(mapped as *mut u8, size as usize);
            for pixel in data.chunks_exact_mut(4) {
                pixel[0] = 0;
                pixel[1] = 0;
                pixel[2] = 255;
                pixel[3] = 255;
            }
            libc::munmap(mapped, size as usize);
            libc::fcntl(
                memfd.as_raw_fd(),
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK,
            );
        }

        #[repr(C)]
        struct UdmabufCreate {
            memfd: u32,
            flags: u32,
            offset: u64,
            size: u64,
        }
        // _IOW('u', 0x42, struct udmabuf_create)
        const UDMABUF_CREATE: libc::c_ulong = 0x4018_7542;
        let mut request = UdmabufCreate {
            memfd: memfd.as_raw_fd() as u32,
            flags: 0,
            offset: 0,
            size: u64::from(size),
        };
        // SAFETY：request 布局与内核 udmabuf_create 一致。
        let fd = unsafe { libc::ioctl(control.as_raw_fd(), UDMABUF_CREATE, &mut request) };
        if fd < 0 {
            eprintln!("UDMABUF_CREATE: {}", std::io::Error::last_os_error());
            return None;
        }
        // SAFETY：fd 由 UDMABUF_CREATE 返回。
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// P3：真实 dma-buf 导入（DRM_PRIME_2）+ VPP 编码，颜色可解码验证。
    #[test]
    #[ignore = "需要 VA-API VideoProc、H.264 编码设备与 /dev/udmabuf"]
    fn dmabuf_import_encodes_red_frame() {
        assert_solid_red_dmabuf(0x3432_5241, "ARGB8888");
    }

    /// XRGB8888 与 ARGB8888 的内存都是 B,G,R,*，导入后颜色必须一致。
    #[test]
    #[ignore = "需要 VA-API VideoProc、H.264 编码设备与 /dev/udmabuf"]
    fn xrgb_dmabuf_import_preserves_channels() {
        assert_solid_red_dmabuf(0x3432_5258, "XRGB8888");
    }

    fn assert_solid_red_dmabuf(fourcc: u32, label: &str) {
        assert_solid_red_dmabuf_sized(fourcc, label, 320, 240);
    }

    /// 1080p 高度不是 16 对齐，覆盖 VPP 输出补边路径。
    #[test]
    #[ignore = "需要 VA-API VideoProc、H.264 编码设备与 /dev/udmabuf"]
    fn xrgb_dmabuf_1080p_preserves_channels() {
        assert_solid_red_dmabuf_sized(0x3432_5258, "XRGB8888-1080p", 1920, 1080);
    }

    #[allow(non_snake_case)]
    fn assert_solid_red_dmabuf_sized(fourcc: u32, label: &str, width: u32, height: u32) {
        use crate::{DmaBufFrame, DmaBufPlane};
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;
        use std::sync::Arc;

        let (WIDTH, HEIGHT) = (width, height);
        let mut encoder = new_encoder(EncoderConfig::new(
            WIDTH,
            HEIGHT,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("VA-API encoder");
        if !encoder.supports_dmabuf() {
            panic!("driver lacks VPP; dmabuf path unavailable");
        }

        // 用 memfd + /dev/udmabuf 造线性 ARGB dma-buf，模拟 compositor 输入。
        let stride = WIDTH * 4;
        let dmabuf_fd = unsafe { create_udmabuf(stride * HEIGHT) }
            .unwrap_or_else(|| panic!("/dev/udmabuf unavailable; cannot test dmabuf import"));
        let dmabuf = Arc::new(DmaBufFrame {
            width: WIDTH,
            height: HEIGHT,
            format: litway_protocol::PixelFormat::Argb8888,
            fourcc,
            planes: vec![DmaBufPlane {
                fd: dmabuf_fd,
                offset: 0,
                stride,
                modifier: 0,
            }],
        });

        let mut packets = match encoder.encode(EncodeFrame::from_dmabuf(Arc::clone(&dmabuf), 0, 7))
        {
            EncodeOutput::Frame(packet) => vec![packet],
            EncodeOutput::Queued => Vec::new(),
            EncodeOutput::Skipped => panic!("dmabuf frame skipped"),
        };
        packets.extend(encoder.flush());
        let packet = packets.into_iter().next().expect("encoded packet");
        assert_eq!(packet.serial, 7);
        assert!(!packet.data.is_empty());

        let mut decoder = Decoder::new().expect("decoder");
        let frame = decoder.decode(&packet.data).expect("decode").expect("frame");
        let (width, height) = frame.dimensions();
        let mut rgba = vec![0u8; width * height * 4];
        frame.write_rgba8(&mut rgba);
        let pixel = &rgba[(height / 2 * width + width / 2) * 4..][..4];
        assert!(pixel[0] > 200, "{label} red channel {}", pixel[0]);
        assert!(pixel[1] < 60, "{label} green channel {}", pixel[1]);
        assert!(pixel[2] < 60, "{label} blue channel {}", pixel[2]);
    }

    fn test_pixels(width: u32, height: u32, n: u32) -> Vec<u8> {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let index = (y * width as usize + x) * 4;
                pixels[index] = ((x + n as usize * 8) % 256) as u8;
                pixels[index + 1] = (y % 256) as u8;
                pixels[index + 2] = 64;
                pixels[index + 3] = 255;
            }
        }
        pixels
    }
}
