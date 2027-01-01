//! XDG-aware Screenshot (`Screenshot_*.png` + clipboard), CUDA-interop NVENC / libx264
//! VideoRecorder (`Recording_*.mp4`, `Replay_*.mp4`) with region cropping and pause/resume,
//! plus full GNOME/Mutter ScreenCast D-Bus suite (`org.gnome.Mutter.ScreenCast`,
//! `org.gnome.Mutter.DisplayConfig`, `org.gnome.Shell.Introspect`) and production-grade
//! driver-paced quad-buffered zero-copy PipeWire DMA-BUF streaming with sealed MemFd
//! fallback, `SPA_PARAM_Format` + `DONT_FIXATE` negotiation, `SPA_CHOICE_Flags` buffer
//! dataType intersection, `SPA_META_Header`, clean teardown, and area cropping.

use crate::render::{CompositorRenderer, FrameConsumer, Nv12ComputeExporter};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use libloading::Library;
use libspa::param::video::{VideoFormat, VideoInfoRaw};
use libspa::pod::serialize::PodSerializer;
use libspa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
use libspa::sys::{
    SPA_CHOICE_Flags, SPA_CHOICE_Range, SPA_DATA_DmaBuf, SPA_DATA_FLAG_MAPPABLE,
    SPA_DATA_FLAG_READABLE, SPA_DATA_FLAG_READWRITE, SPA_DATA_MemFd, SPA_FORMAT_VIDEO_format,
    SPA_FORMAT_VIDEO_framerate, SPA_FORMAT_VIDEO_maxFramerate, SPA_FORMAT_VIDEO_modifier,
    SPA_FORMAT_VIDEO_size, SPA_MEDIA_SUBTYPE_raw, SPA_MEDIA_TYPE_video, SPA_META_Header,
    SPA_PARAM_BUFFERS_blocks, SPA_PARAM_BUFFERS_buffers, SPA_PARAM_BUFFERS_dataType,
    SPA_PARAM_BUFFERS_size, SPA_PARAM_BUFFERS_stride, SPA_PARAM_Buffers, SPA_PARAM_EnumFormat,
    SPA_PARAM_Format, SPA_PARAM_META_size, SPA_PARAM_META_type, SPA_PARAM_Meta,
    SPA_POD_PROP_FLAG_DONT_FIXATE, SPA_POD_PROP_FLAG_MANDATORY, SPA_TYPE_Choice, SPA_TYPE_Id,
    SPA_TYPE_Int, SPA_TYPE_OBJECT_Format, SPA_TYPE_OBJECT_ParamBuffers, SPA_TYPE_OBJECT_ParamMeta,
    SPA_TYPE_Object, spa_buffer_find_meta_data, spa_hook, spa_meta_header, spa_pod_find_prop,
};
use libspa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Rectangle};
use noir_core::config::CaptureConfig;
use noir_core::xdg;
use noir_gpu::{
    DmaBufExportDescriptor, ExportedDmaBuf, Extent3D, ImageCopyTexture, Origin3D, Texture,
    TextureAspect, TextureFormat, TextureUsages,
};
use noir_wayland::PendingClipboardPayload;
use pipewire as pw;
use rustix::event::{EventfdFlags, eventfd};
use rustix::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, c_void};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use zbus::object_server::SignalEmitter;
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant, interface};

pub fn save_screenshot_async(
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    clipboard: PendingClipboardPayload,
    override_dir: Option<String>,
) -> String {
    let dir = xdg::pictures_dir(override_dir.as_deref());
    let filename = xdg::screenshot_filename(None);
    let display_name = filename.clone();
    std::thread::spawn(move || {
        let mut png = Vec::with_capacity(rgba.len() / 2);
        if let Err(e) =
            PngEncoder::new(&mut png).write_image(&rgba, width, height, ExtendedColorType::Rgba8)
        {
            error!("PNG encode failed: {e}");
            return;
        }
        let shared: Arc<[u8]> = Arc::from(png);
        clipboard.fulfill(shared.clone());
        if std::fs::create_dir_all(&dir).is_ok() {
            let path = dir.join(filename);
            match std::fs::write(&path, &shared) {
                Ok(()) => info!(path = %path.display(), "Saved screenshot"),
                Err(e) => error!(path = %path.display(), "Screenshot write failed: {e}"),
            }
        }
    });
    display_name
}

const RING_SLOTS: usize = 4;

enum RecMsg {
    Frame {
        slot: usize,
        pts_us: i64,
        cpu_nv12: Option<Vec<u8>>,
    },
    SaveReplay(PathBuf),
    Stop,
}

#[repr(C)]
struct CudaExtMemDesc {
    handle_type: u32,
    fd: i32,
    size: u64,
    flags: u32,
}
#[repr(C)]
struct CudaExtBufDesc {
    offset: u64,
    size: u64,
    flags: u32,
}
#[repr(C)]
struct CudaMemcpy2D {
    src_x: usize,
    src_y: usize,
    src_ty: u32,
    src_host: *const c_void,
    src_dev: u64,
    src_arr: *const c_void,
    src_pitch: usize,
    dst_x: usize,
    dst_y: usize,
    dst_ty: u32,
    dst_host: *mut c_void,
    dst_dev: u64,
    dst_arr: *mut c_void,
    dst_pitch: usize,
    w_bytes: usize,
    h: usize,
}
#[repr(C)]
struct AvCudaDevCtx {
    cuda_ctx: *mut c_void,
    stream: *mut c_void,
}

struct CudaApi {
    _lib: Library,
    push: unsafe extern "C" fn(*mut c_void) -> i32,
    pop: unsafe extern "C" fn(*mut *mut c_void) -> i32,
    import_mem: unsafe extern "C" fn(*mut *mut c_void, *const CudaExtMemDesc) -> i32,
    get_buf: unsafe extern "C" fn(*mut u64, *mut c_void, *const CudaExtBufDesc) -> i32,
    destroy_mem: unsafe extern "C" fn(*mut c_void) -> i32,
    copy_2d: unsafe extern "C" fn(*const CudaMemcpy2D, *mut c_void) -> i32,
    sync: unsafe extern "C" fn(*mut c_void) -> i32,
}
impl CudaApi {
    unsafe fn load() -> Option<Self> {
        let lib = unsafe { Library::new("libcuda.so.1").ok()? };
        unsafe {
            Some(Self {
                push: *lib.get(b"cuCtxPushCurrent_v2\0").ok()?,
                pop: *lib.get(b"cuCtxPopCurrent_v2\0").ok()?,
                import_mem: *lib.get(b"cuImportExternalMemory\0").ok()?,
                get_buf: *lib.get(b"cuExternalMemoryGetMappedBuffer\0").ok()?,
                destroy_mem: *lib.get(b"cuDestroyExternalMemory\0").ok()?,
                copy_2d: *lib.get(b"cuMemcpy2DAsync_v2\0").ok()?,
                sync: *lib.get(b"cuStreamSynchronize\0").ok()?,
                _lib: lib,
            })
        }
    }
}

struct ExportSlot {
    fd: OwnedFd,
    total_size: u64,
    y_off: u64,
    uv_off: u64,
    pitch: u32,
}

pub struct VideoRecorder {
    exporter: Nv12ComputeExporter,
    tx: mpsc::SyncSender<RecMsg>,
    thread: Option<JoinHandle<()>>,
    nvenc: bool,
    cursor: usize,
    start: Instant,
    last: Instant,
    interval: Duration,
    videos_override: Option<String>,
    direct: bool,
    paused: bool,
    pause_started: Option<Instant>,
    paused_total: Duration,
}

impl VideoRecorder {
    pub fn start(
        renderer: &CompositorRenderer,
        cfg: &CaptureConfig,
        direct: bool,
        region: Option<[u32; 4]>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        ffmpeg_next::init()?;
        let ext = renderer.extent();
        let (ox, oy, rw, rh) = match region {
            Some([x, y, w, h]) => {
                let x = x.min(ext.width.saturating_sub(2));
                let y = y.min(ext.height.saturating_sub(2));
                let w = w.min(ext.width - x) & !1;
                let h = h.min(ext.height - y) & !1;
                (x, y, w.max(2), h.max(2))
            }
            None => (0, 0, ext.width & !1, ext.height & !1),
        };
        let exporter = Nv12ComputeExporter::new(
            &renderer.device,
            &renderer.queue,
            ox,
            oy,
            rw,
            rh,
            RING_SLOTS,
        )?;
        let slots: Vec<_> = exporter
            .slots
            .iter()
            .map(|s| {
                Ok::<_, std::io::Error>(ExportSlot {
                    fd: s.fd.try_clone()?,
                    total_size: s.total_size,
                    y_off: s.y_offset,
                    uv_off: s.uv_offset,
                    pitch: s.pitch,
                })
            })
            .collect::<Result<_, _>>()?;
        let direct_path = direct.then(|| {
            xdg::recordings_dir(cfg.output_videos.as_deref()).join(xdg::recording_filename())
        });
        let (tx, rx) = mpsc::sync_channel::<RecMsg>(RING_SLOTS - 1);
        let (rtx, rrx) = mpsc::sync_channel::<Result<bool, String>>(1);
        let (w, h, fps, bitrate, replay_s, prefer_nvenc) = (
            exporter.width,
            exporter.height,
            cfg.fps.max(1),
            cfg.bitrate_mbps * 1000,
            cfg.replay_seconds,
            cfg.prefer_nvenc,
        );
        let thread = std::thread::spawn(move || {
            if let Err(e) = encoder_loop(
                w,
                h,
                fps,
                bitrate,
                replay_s,
                prefer_nvenc,
                direct_path,
                slots,
                rx,
                rtx.clone(),
            ) {
                let _ = rtx.send(Err(e.to_string()));
                error!("Video encoder failed: {e}");
            }
        });
        let nvenc = rrx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "encoder init timeout")?
            .map_err(std::io::Error::other)?;
        Ok(Self {
            exporter,
            tx,
            thread: Some(thread),
            nvenc,
            cursor: 0,
            start: Instant::now(),
            last: Instant::now() - Duration::from_secs(1),
            interval: Duration::from_nanos(1_000_000_000 / u64::from(fps)),
            videos_override: cfg.output_videos.clone(),
            direct,
            paused: false,
            pause_started: None,
            paused_total: Duration::ZERO,
        })
    }

    pub fn is_direct(&self) -> bool {
        self.direct
    }
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn toggle_pause(&mut self) -> bool {
        if self.paused {
            if let Some(ps) = self.pause_started.take() {
                self.paused_total += ps.elapsed();
            }
            self.paused = false;
        } else {
            self.paused = true;
            self.pause_started = Some(Instant::now());
        }
        self.paused
    }

    pub fn elapsed_recording(&self) -> Duration {
        let active_pause = self.pause_started.map_or(Duration::ZERO, |ps| ps.elapsed());
        self.start
            .elapsed()
            .saturating_sub(self.paused_total + active_pause)
    }

    pub fn save_replay(&self) -> String {
        let name = xdg::replay_filename();
        let path = xdg::replays_dir(self.videos_override.as_deref()).join(&name);
        let _ = self.tx.send(RecMsg::SaveReplay(path));
        name
    }

    pub fn stop(mut self) {
        let _ = self.tx.send(RecMsg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl FrameConsumer for VideoRecorder {
    fn wants_frame(&self) -> bool {
        !self.paused && self.last.elapsed() >= self.interval
    }
    fn consume_captured_frame(&mut self, renderer: &CompositorRenderer, frame: &Texture) {
        if !self.wants_frame() {
            return;
        }
        self.last = Instant::now();
        let slot = self.cursor;
        self.cursor = (self.cursor + 1) % RING_SLOTS;
        if self
            .exporter
            .convert(&renderer.device, &renderer.queue, frame, slot)
            .is_err()
        {
            return;
        }
        let cpu_nv12 = (!self.nvenc)
            .then(|| {
                self.exporter
                    .readback_nv12(&renderer.device, &renderer.queue, slot)
                    .ok()
            })
            .flatten();
        let _ = self.tx.try_send(RecMsg::Frame {
            slot,
            pts_us: self.elapsed_recording().as_micros() as i64,
            cpu_nv12,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn encoder_loop(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    replay_s: u32,
    prefer_nvenc: bool,
    direct_path: Option<PathBuf>,
    slots: Vec<ExportSlot>,
    rx: mpsc::Receiver<RecMsg>,
    ready: mpsc::SyncSender<Result<bool, String>>,
) -> Result<(), Box<dyn std::error::Error>> {
    use ffmpeg_next::ffi as ff;
    unsafe {
        let cuda = if prefer_nvenc { CudaApi::load() } else { None };
        let mut hw_dev: *mut ff::AVBufferRef = ptr::null_mut();
        let mut nvenc = cuda.is_some()
            && ff::av_hwdevice_ctx_create(
                &mut hw_dev,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                ptr::null(),
                ptr::null_mut(),
                0,
            ) >= 0
            && !hw_dev.is_null();

        let mut codec = ff::avcodec_find_encoder_by_name(if nvenc {
            c"h264_nvenc".as_ptr()
        } else {
            c"libx264".as_ptr()
        });
        if codec.is_null() && nvenc {
            nvenc = false;
            codec = ff::avcodec_find_encoder_by_name(c"libx264".as_ptr());
        }
        if codec.is_null() {
            return Err("no H.264 encoder available".into());
        }

        let ctx = ff::avcodec_alloc_context3(codec);
        (*ctx).width = width as i32;
        (*ctx).height = height as i32;
        (*ctx).time_base = ff::AVRational {
            num: 1,
            den: 1_000_000,
        };
        (*ctx).framerate = ff::AVRational {
            num: fps as i32,
            den: 1,
        };
        (*ctx).bit_rate = i64::from(bitrate_kbps) * 1000;
        (*ctx).gop_size = (fps * 2) as i32;
        (*ctx).max_b_frames = 0;

        let mut ext_mems = Vec::new();
        let mut hw_frames: *mut ff::AVBufferRef = ptr::null_mut();
        if nvenc && let Some(ref api) = cuda {
            (*ctx).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
            hw_frames = ff::av_hwframe_ctx_alloc(hw_dev);
            let fr = (*hw_frames).data.cast::<ff::AVHWFramesContext>();
            (*fr).format = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
            (*fr).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            (*fr).width = width as i32;
            (*fr).height = height as i32;
            (*fr).initial_pool_size = RING_SLOTS as i32;
            if ff::av_hwframe_ctx_init(hw_frames) < 0 {
                nvenc = false;
                ff::av_buffer_unref(&mut hw_frames);
            } else {
                (*ctx).hw_frames_ctx = ff::av_buffer_ref(hw_frames);
                let hd = (*hw_dev).data.cast::<ff::AVHWDeviceContext>();
                let cd = (*hd).hwctx.cast::<AvCudaDevCtx>();
                (api.push)((*cd).cuda_ctx);
                let mut fail = false;
                for s in &slots {
                    let mut h = ptr::null_mut();
                    let hd_desc = CudaExtMemDesc {
                        handle_type: 1,
                        fd: s.fd.as_raw_fd(),
                        size: s.total_size,
                        flags: 0,
                    };
                    let bd = CudaExtBufDesc {
                        offset: 0,
                        size: s.total_size,
                        flags: 0,
                    };
                    let mut dptr = 0u64;
                    if (api.import_mem)(&mut h, &hd_desc) != 0
                        || (api.get_buf)(&mut dptr, h, &bd) != 0
                    {
                        fail = true;
                        break;
                    }
                    ext_mems.push((h, dptr));
                }
                let mut prev = ptr::null_mut();
                (api.pop)(&mut prev);
                if fail {
                    nvenc = false;
                    for (h, _) in ext_mems.drain(..) {
                        (api.destroy_mem)(h);
                    }
                    ff::av_buffer_unref(&mut (*ctx).hw_frames_ctx);
                    ff::av_buffer_unref(&mut hw_frames);
                } else {
                    ff::av_opt_set((*ctx).priv_data, c"preset".as_ptr(), c"p4".as_ptr(), 0);
                }
            }
        }
        if !nvenc {
            (*ctx).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            ff::av_opt_set(
                (*ctx).priv_data,
                c"preset".as_ptr(),
                c"ultrafast".as_ptr(),
                0,
            );
        }
        if ff::avcodec_open2(ctx, codec, ptr::null_mut()) < 0 {
            return Err("avcodec_open2 failed".into());
        }
        let _ = ready.send(Ok(nvenc));
        info!(
            backend = if nvenc { "h264_nvenc" } else { "libx264" },
            width, height, "Recorder active"
        );

        let mut direct_mux = direct_path.as_ref().and_then(|p| open_mux(p, ctx).ok());
        let mut ring: VecDeque<(Vec<u8>, i64, i64, bool)> = VecDeque::new();
        let max_us = i64::from(replay_s.max(1)) * 1_000_000;
        let pkt = ff::av_packet_alloc();
        let frame = ff::av_frame_alloc();

        while let Ok(msg) = rx.recv() {
            match msg {
                RecMsg::Frame {
                    slot,
                    pts_us,
                    cpu_nv12,
                } => {
                    if nvenc
                        && let Some(ref api) = cuda
                        && let Some(&(_, dptr)) = ext_mems.get(slot)
                    {
                        ff::av_frame_unref(frame);
                        if ff::av_hwframe_get_buffer(hw_frames, frame, 0) < 0 {
                            continue;
                        }
                        (*frame).pts = pts_us;
                        let hd = (*hw_dev).data.cast::<ff::AVHWDeviceContext>();
                        let cd = (*hd).hwctx.cast::<AvCudaDevCtx>();
                        (api.push)((*cd).cuda_ctx);
                        let s = &slots[slot];
                        let cy = CudaMemcpy2D {
                            src_x: 0,
                            src_y: 0,
                            src_ty: 2,
                            src_host: ptr::null(),
                            src_dev: dptr + s.y_off,
                            src_arr: ptr::null(),
                            src_pitch: s.pitch as usize,
                            dst_x: 0,
                            dst_y: 0,
                            dst_ty: 2,
                            dst_host: ptr::null_mut(),
                            dst_dev: (*frame).data[0] as u64,
                            dst_arr: ptr::null_mut(),
                            dst_pitch: (*frame).linesize[0] as usize,
                            w_bytes: width as usize,
                            h: height as usize,
                        };
                        let cuv = CudaMemcpy2D {
                            src_x: 0,
                            src_y: 0,
                            src_ty: 2,
                            src_host: ptr::null(),
                            src_dev: dptr + s.uv_off,
                            src_arr: ptr::null(),
                            src_pitch: s.pitch as usize,
                            dst_x: 0,
                            dst_y: 0,
                            dst_ty: 2,
                            dst_host: ptr::null_mut(),
                            dst_dev: (*frame).data[1] as u64,
                            dst_arr: ptr::null_mut(),
                            dst_pitch: (*frame).linesize[1] as usize,
                            w_bytes: width as usize,
                            h: height.div_ceil(2) as usize,
                        };
                        (api.copy_2d)(&cy, (*cd).stream);
                        (api.copy_2d)(&cuv, (*cd).stream);
                        (api.sync)((*cd).stream);
                        let mut prev = ptr::null_mut();
                        (api.pop)(&mut prev);
                        if ff::avcodec_send_frame(ctx, frame) >= 0 {
                            drain_pkts(ctx, pkt, direct_mux.as_mut(), &mut ring, max_us);
                        }
                    } else if let Some(bytes) = cpu_nv12 {
                        ff::av_frame_unref(frame);
                        (*frame).width = width as i32;
                        (*frame).height = height as i32;
                        (*frame).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
                        if ff::av_frame_get_buffer(frame, 32) < 0 {
                            continue;
                        }
                        (*frame).pts = pts_us;
                        let s = &slots[slot];
                        for r in 0..height as usize {
                            let src = s.y_off as usize + r * s.pitch as usize;
                            if src + width as usize <= bytes.len() {
                                ptr::copy_nonoverlapping(
                                    bytes[src..].as_ptr(),
                                    (*frame).data[0].add(r * (*frame).linesize[0] as usize),
                                    width as usize,
                                );
                            }
                        }
                        for r in 0..height.div_ceil(2) as usize {
                            let src = s.uv_off as usize + r * s.pitch as usize;
                            if src + width as usize <= bytes.len() {
                                ptr::copy_nonoverlapping(
                                    bytes[src..].as_ptr(),
                                    (*frame).data[1].add(r * (*frame).linesize[1] as usize),
                                    width as usize,
                                );
                            }
                        }
                        if ff::avcodec_send_frame(ctx, frame) >= 0 {
                            drain_pkts(ctx, pkt, direct_mux.as_mut(), &mut ring, max_us);
                        }
                    }
                }
                RecMsg::SaveReplay(path) => {
                    if let Ok(mut mux) = open_mux(&path, ctx) {
                        let base = ring.front().map_or(0, |e| e.1);
                        for (b, pts, dts, kf) in &ring {
                            write_pkt(&mut mux, b, pts - base, dts - base, *kf);
                        }
                        close_mux(mux);
                        info!(path = %path.display(), "Saved replay");
                    }
                }
                RecMsg::Stop => break,
            }
        }
        ff::avcodec_send_frame(ctx, ptr::null());
        drain_pkts(ctx, pkt, direct_mux.as_mut(), &mut ring, max_us);
        if let Some(m) = direct_mux {
            close_mux(m);
        }
        ff::av_frame_free(&mut (frame as *mut _));
        ff::av_packet_free(&mut (pkt as *mut _));
        if let Some(ref api) = cuda {
            for (h, _) in ext_mems {
                (api.destroy_mem)(h);
            }
        }
        ff::avcodec_free_context(&mut (ctx as *mut _));
        if !hw_frames.is_null() {
            ff::av_buffer_unref(&mut hw_frames);
        }
        if !hw_dev.is_null() {
            ff::av_buffer_unref(&mut hw_dev);
        }
    }
    Ok(())
}

struct Mux {
    fmt: *mut ffmpeg_next::ffi::AVFormatContext,
    stream: *mut ffmpeg_next::ffi::AVStream,
}
unsafe fn open_mux(
    path: &Path,
    ctx: *mut ffmpeg_next::ffi::AVCodecContext,
) -> Result<Mux, Box<dyn std::error::Error>> {
    use ffmpeg_next::ffi as ff;
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let cp = CString::new(path.to_string_lossy().as_bytes())?;
    let mut fmt = ptr::null_mut();
    unsafe {
        if ff::avformat_alloc_output_context2(&mut fmt, ptr::null(), ptr::null(), cp.as_ptr()) < 0 {
            return Err("alloc_output failed".into());
        }
        let st = ff::avformat_new_stream(fmt, ptr::null());
        ff::avcodec_parameters_from_context((*st).codecpar, ctx);
        (*st).time_base = (*ctx).time_base;
        let need_file = ((*(*fmt).oformat).flags & ff::AVFMT_NOFILE) == 0;
        if need_file && ff::avio_open(&mut (*fmt).pb, cp.as_ptr(), ff::AVIO_FLAG_WRITE) < 0 {
            ff::avformat_free_context(fmt);
            return Err("avio_open failed".into());
        }
        if ff::avformat_write_header(fmt, ptr::null_mut()) < 0 {
            if need_file && !(*fmt).pb.is_null() {
                ff::avio_closep(&mut (*fmt).pb);
            }
            ff::avformat_free_context(fmt);
            return Err("write_header failed".into());
        }
        Ok(Mux { fmt, stream: st })
    }
}
unsafe fn drain_pkts(
    ctx: *mut ffmpeg_next::ffi::AVCodecContext,
    pkt: *mut ffmpeg_next::ffi::AVPacket,
    mut direct: Option<&mut Mux>,
    ring: &mut VecDeque<(Vec<u8>, i64, i64, bool)>,
    max_us: i64,
) {
    use ffmpeg_next::ffi as ff;
    unsafe {
        while ff::avcodec_receive_packet(ctx, pkt) >= 0 {
            let bytes = std::slice::from_raw_parts((*pkt).data, (*pkt).size as usize).to_vec();
            let kf = ((*pkt).flags & ff::AV_PKT_FLAG_KEY) != 0;
            let (pts, dts) = ((*pkt).pts, (*pkt).dts);
            if let Some(ref mut m) = direct {
                ff::av_packet_rescale_ts(pkt, (*ctx).time_base, (*m.stream).time_base);
                (*pkt).stream_index = (*m.stream).index;
                ff::av_interleaved_write_frame(m.fmt, pkt);
            } else {
                ring.push_back((bytes, pts, dts, kf));
                while ring.front().is_some_and(|f| pts - f.1 > max_us) {
                    ring.pop_front();
                    while ring.front().is_some_and(|f| !f.3) {
                        ring.pop_front();
                    }
                }
            }
            ff::av_packet_unref(pkt);
        }
    }
}
unsafe fn write_pkt(m: &mut Mux, bytes: &[u8], pts: i64, dts: i64, kf: bool) {
    use ffmpeg_next::ffi as ff;
    unsafe {
        let pkt = ff::av_packet_alloc();
        ff::av_new_packet(pkt, bytes.len() as i32);
        ptr::copy_nonoverlapping(bytes.as_ptr(), (*pkt).data, bytes.len());
        (*pkt).pts = pts;
        (*pkt).dts = dts;
        (*pkt).flags = if kf { ff::AV_PKT_FLAG_KEY } else { 0 };
        (*pkt).stream_index = (*m.stream).index;
        ff::av_packet_rescale_ts(
            pkt,
            ff::AVRational {
                num: 1,
                den: 1_000_000,
            },
            (*m.stream).time_base,
        );
        ff::av_interleaved_write_frame(m.fmt, pkt);
        ff::av_packet_free(&mut (pkt as *mut _));
    }
}
unsafe fn close_mux(m: Mux) {
    use ffmpeg_next::ffi as ff;
    unsafe {
        ff::av_write_trailer(m.fmt);
        if ((*(*m.fmt).oformat).flags & ff::AVFMT_NOFILE) == 0 && !(*m.fmt).pb.is_null() {
            ff::avio_closep(&mut (*m.fmt).pb);
        }
        ff::avformat_free_context(m.fmt);
    }
}

// =============================================================================
// PipeWire ScreenCast Host (driver-paced quad-buffered DMA-BUF + sealed MemFd)
// =============================================================================

const PW_DMABUF_SLOTS: usize = 4;

#[derive(Clone, Debug)]
pub struct IntrospectWindow {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub focused: bool,
    pub hidden: bool,
    pub width: u32,
    pub height: u32,
}

enum ScCmd {
    Start {
        sid: u32,
        w: u32,
        h: u32,
        fps: u32,
        region: Option<[u32; 4]>,
        reply: mpsc::Sender<Result<u32, String>>,
    },
    Stop {
        sid: u32,
    },
}

enum PwCtrl {
    Trigger,
    Stop,
}

struct DmaBufPool {
    alive: Vec<bool>,
    writable: VecDeque<usize>,
    ready: VecDeque<usize>,
}

impl DmaBufPool {
    fn new(slot_count: usize) -> Self {
        Self {
            alive: vec![false; slot_count],
            writable: VecDeque::with_capacity(slot_count),
            ready: VecDeque::with_capacity(slot_count),
        }
    }

    fn reset(&mut self) {
        self.alive.fill(false);
        self.writable.clear();
        self.ready.clear();
    }

    fn register_slot(&mut self, slot: usize) {
        if let Some(a) = self.alive.get_mut(slot) {
            *a = true;
        }
    }

    fn unregister_slot(&mut self, slot: usize) {
        if let Some(a) = self.alive.get_mut(slot) {
            *a = false;
        }
        self.writable.retain(|&s| s != slot);
        self.ready.retain(|&s| s != slot);
    }

    fn mark_writable(&mut self, slot: usize) {
        if self.alive.get(slot).copied().unwrap_or(false)
            && !self.writable.contains(&slot)
            && !self.ready.contains(&slot)
        {
            self.writable.push_back(slot);
        }
    }

    fn take_writable(&mut self) -> Option<usize> {
        while let Some(slot) = self.writable.pop_front() {
            if self.alive.get(slot).copied().unwrap_or(false) {
                return Some(slot);
            }
        }
        None
    }

    fn push_ready(&mut self, slot: usize) {
        if !self.alive.get(slot).copied().unwrap_or(false) {
            return;
        }
        while let Some(stale) = self.ready.pop_front() {
            if stale != slot && self.alive.get(stale).copied().unwrap_or(false) {
                self.writable.push_back(stale);
            }
        }
        self.ready.push_back(slot);
    }

    fn take_ready(&mut self) -> Option<usize> {
        while let Some(slot) = self.ready.pop_front() {
            if self.alive.get(slot).copied().unwrap_or(false) {
                return Some(slot);
            }
        }
        None
    }
}

struct ActiveSc {
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    using_dmabuf: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    pool: Arc<Mutex<DmaBufPool>>,
    exports: Vec<ExportedDmaBuf>,
    interval: Duration,
    last_sent: Instant,
    mem_tx: mpsc::SyncSender<Vec<u8>>,
    ctrl_tx: pw::channel::Sender<PwCtrl>,
    pw_thread: Option<JoinHandle<()>>,
}

impl Drop for ActiveSc {
    fn drop(&mut self) {
        self.streaming.store(false, Ordering::Relaxed);
        let _ = self.ctrl_tx.send(PwCtrl::Stop);
        if let Some(t) = self.pw_thread.take() {
            let _ = t.join();
        }
    }
}

pub struct ScreenCastHost {
    efd: OwnedFd,
    rx: mpsc::Receiver<ScCmd>,
    st: Arc<Mutex<DbusSt>>,
    streams: HashMap<u32, ActiveSc>,
}

impl ScreenCastHost {
    pub fn spawn(
        output_name: String,
        make: String,
        model: String,
        serial: String,
        w: u32,
        h: u32,
        fps: u32,
    ) -> std::io::Result<Self> {
        let efd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        let raw_fd = efd.as_raw_fd();
        let (tx, rx) = mpsc::channel();
        let st = Arc::new(Mutex::new(DbusSt {
            next_s: 1,
            next_st: 1,
            map: HashMap::new(),
            regions: HashMap::new(),
            output_name,
            make,
            model,
            serial,
            w,
            h,
            fps,
            windows: Vec::new(),
            tx,
            wake: raw_fd,
        }));
        let st_bg = st.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio");
            rt.block_on(async move {
                match zbus::connection::Builder::session()
                    .name("org.gnome.Mutter.ScreenCast")
                    .serve_at(
                        "/org/gnome/Mutter/ScreenCast",
                        MutterSc { st: st_bg.clone() },
                    )
                    .name("org.gnome.Mutter.DisplayConfig")
                    .serve_at(
                        "/org/gnome/Mutter/DisplayConfig",
                        MutterDisplayConfig { st: st_bg.clone() },
                    )
                    .name("org.gnome.Shell.Introspect")
                    .serve_at(
                        "/org/gnome/Shell/Introspect",
                        ShellIntrospect { st: st_bg.clone() },
                    )
                    .build()
                    .await
                {
                    Ok(_conn) => {
                        info!(
                            "Serving org.gnome.Mutter.ScreenCast + DisplayConfig + Shell.Introspect"
                        );
                        let _ = ready_tx.send(true);
                        std::future::pending::<()>().await;
                    }
                    Err(e) => {
                        warn!("D-Bus portal host bind failed: {e}");
                        let _ = ready_tx.send(false);
                    }
                }
            });
        });
        let _ = ready_rx.recv_timeout(Duration::from_secs(2));
        Ok(Self {
            efd,
            rx,
            st,
            streams: HashMap::new(),
        })
    }

    pub fn sync_windows(&self, windows: Vec<IntrospectWindow>) {
        if let Ok(mut g) = self.st.lock() {
            g.windows = windows;
        }
    }

    pub fn drain_commands(&mut self, renderer: &CompositorRenderer) {
        let mut buf = [0u8; 8];
        let _ = rustix::io::read(&self.efd, &mut buf);
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                ScCmd::Start {
                    sid,
                    w,
                    h,
                    fps,
                    region,
                    reply,
                } => {
                    self.streams.remove(&sid);

                    let ext = renderer.extent();
                    let (ox, oy, sw, sh) = match region {
                        Some([rx, ry, rw, rh]) => {
                            let x = rx.min(ext.width.saturating_sub(2));
                            let y = ry.min(ext.height.saturating_sub(2));
                            let cw = rw.min(ext.width - x).max(2);
                            let ch = rh.min(ext.height - y).max(2);
                            (x, y, cw, ch)
                        }
                        None => (0, 0, w.min(ext.width).max(2), h.min(ext.height).max(2)),
                    };

                    let (exports, modifier, dmabuf_stride) =
                        export_dmabuf_ring(renderer, sw, sh, PW_DMABUF_SLOTS);
                    let mut dmabuf_fds = Vec::with_capacity(exports.len());
                    for e in &exports {
                        match e.fd.try_clone() {
                            Ok(cloned) => dmabuf_fds.push(cloned),
                            Err(err) => {
                                warn!("Failed cloning DMA-BUF fd for PipeWire slot: {err}");
                                break;
                            }
                        }
                    }
                    let slot_count = dmabuf_fds.len();
                    let dmabuf_enabled = slot_count > 0;
                    let pool = Arc::new(Mutex::new(DmaBufPool::new(slot_count)));
                    let using_dmabuf = Arc::new(AtomicBool::new(false));
                    let streaming = Arc::new(AtomicBool::new(false));
                    let (mem_tx, mem_rx) = mpsc::sync_channel::<Vec<u8>>(2);
                    let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwCtrl>();

                    match start_pw(
                        sw,
                        sh,
                        fps.max(1),
                        dmabuf_fds,
                        dmabuf_stride,
                        modifier,
                        using_dmabuf.clone(),
                        streaming.clone(),
                        pool.clone(),
                        mem_rx,
                        ctrl_rx,
                    ) {
                        Ok((nid, pw_thread)) => {
                            info!(
                                sid,
                                nid,
                                ox,
                                oy,
                                w = sw,
                                h = sh,
                                dmabuf = dmabuf_enabled,
                                dmabuf_slots = slot_count,
                                modifier = format!("{modifier:#x}"),
                                stride = dmabuf_stride,
                                "Started PipeWire screencast stream"
                            );
                            self.streams.insert(
                                sid,
                                ActiveSc {
                                    ox,
                                    oy,
                                    w: sw,
                                    h: sh,
                                    using_dmabuf,
                                    streaming,
                                    pool,
                                    exports,
                                    interval: Duration::from_nanos(
                                        1_000_000_000 / u64::from(fps.max(1)),
                                    ),
                                    last_sent: Instant::now() - Duration::from_secs(1),
                                    mem_tx,
                                    ctrl_tx,
                                    pw_thread: Some(pw_thread),
                                },
                            );
                            let _ = reply.send(Ok(nid));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                ScCmd::Stop { sid } => {
                    if self.streams.remove(&sid).is_some() {
                        info!(sid, "Stopped PipeWire screencast stream");
                    }
                }
            }
        }
    }
}

fn export_dmabuf_ring(
    renderer: &CompositorRenderer,
    w: u32,
    h: u32,
    target_slots: usize,
) -> (Vec<ExportedDmaBuf>, u64, u32) {
    let usage = TextureUsages::COPY_DESTINATION
        | TextureUsages::TEXTURE_BINDING
        | TextureUsages::COPY_SOURCE;

    let mut candidates = vec![0u64];
    for m in renderer.supported_drm_modifiers(noir_wayland::DRM_FORMAT_XRGB8888) {
        if m != 0 && !candidates.contains(&m) {
            candidates.push(m);
        }
    }

    for modifier in candidates {
        let Ok(first) = renderer
            .device
            .create_exported_dmabuf_texture(&DmaBufExportDescriptor {
                label: Some("pw_sc_dmabuf_0"),
                width: w,
                height: h,
                format: TextureFormat::Bgra8Unorm,
                usage,
                modifiers: &[modifier],
            })
        else {
            continue;
        };
        let stride = first.planes.first().map_or(w * 4, |p| p.stride);
        let mut ring = Vec::with_capacity(target_slots);
        ring.push(first);
        for i in 1..target_slots {
            match renderer
                .device
                .create_exported_dmabuf_texture(&DmaBufExportDescriptor {
                    label: Some(&format!("pw_sc_dmabuf_{i}")),
                    width: w,
                    height: h,
                    format: TextureFormat::Bgra8Unorm,
                    usage,
                    modifiers: &[modifier],
                }) {
                Ok(exp) => {
                    let s = exp.planes.first().map_or(w * 4, |p| p.stride);
                    if s == stride {
                        ring.push(exp);
                    } else {
                        warn!(
                            expected = stride,
                            got = s,
                            "DMA-BUF slot stride mismatch; capping ring size"
                        );
                        break;
                    }
                }
                Err(e) => {
                    debug!(%e, slot = i, "Stopped expanding DMA-BUF ring");
                    break;
                }
            }
        }
        return (ring, modifier, stride);
    }

    warn!("DMA-BUF export unavailable for PipeWire; falling back to MemFd");
    (Vec::new(), 0, w * 4)
}

fn copy_frame_region(
    renderer: &CompositorRenderer,
    src: &Texture,
    dst: &Texture,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
) -> Result<(), noir_gpu::GpuError> {
    if ox == 0
        && oy == 0
        && w == src.extent().width
        && h == src.extent().height
        && w == dst.extent().width
        && h == dst.extent().height
    {
        return renderer.copy_texture(src, dst);
    }
    let ext = Extent3D {
        width: w
            .min(src.extent().width.saturating_sub(ox))
            .min(dst.extent().width),
        height: h
            .min(src.extent().height.saturating_sub(oy))
            .min(dst.extent().height),
        depth_or_array_layers: 1,
    };
    let mut enc = renderer
        .device
        .create_command_encoder(Some("pw_copy_region"))?;
    enc.copy_texture_to_texture(
        ImageCopyTexture {
            texture: src,
            mip_level: 0,
            origin: Origin3D { x: ox, y: oy, z: 0 },
            aspect: TextureAspect::All,
        },
        ImageCopyTexture {
            texture: dst,
            mip_level: 0,
            origin: Origin3D::ZERO,
            aspect: TextureAspect::All,
        },
        ext,
    )?;
    renderer.queue.submit([enc.finish()?])?;
    renderer.queue.wait_idle()
}

fn readback_frame_region(
    renderer: &CompositorRenderer,
    src: &Texture,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
) -> Result<Vec<u8>, noir_gpu::GpuError> {
    if ox == 0 && oy == 0 && w == src.extent().width && h == src.extent().height {
        return renderer.readback_bgra(src, w, h);
    }
    renderer.queue.readback_texture_region(
        src,
        0,
        Origin3D { x: ox, y: oy, z: 0 },
        Extent3D {
            width: w.min(src.extent().width.saturating_sub(ox)),
            height: h.min(src.extent().height.saturating_sub(oy)),
            depth_or_array_layers: 1,
        },
    )
}

impl FrameConsumer for ScreenCastHost {
    fn wants_frame(&self) -> bool {
        self.streams
            .values()
            .any(|s| s.streaming.load(Ordering::Relaxed) && s.last_sent.elapsed() >= s.interval)
    }

    fn consume_captured_frame(&mut self, renderer: &CompositorRenderer, frame: &Texture) {
        for s in self.streams.values_mut() {
            if !s.streaming.load(Ordering::Relaxed) || s.last_sent.elapsed() < s.interval {
                continue;
            }
            if s.using_dmabuf.load(Ordering::Relaxed) && !s.exports.is_empty() {
                let slot = s.pool.lock().ok().and_then(|mut p| p.take_writable());
                let Some(slot_idx) = slot else {
                    let _ = s.ctrl_tx.send(PwCtrl::Trigger);
                    continue;
                };
                if let Some(exp) = s.exports.get(slot_idx) {
                    if copy_frame_region(renderer, frame, &exp.texture, s.ox, s.oy, s.w, s.h)
                        .is_ok()
                    {
                        s.last_sent = Instant::now();
                        if let Ok(mut p) = s.pool.lock() {
                            p.push_ready(slot_idx);
                        }
                        let _ = s.ctrl_tx.send(PwCtrl::Trigger);
                    } else if let Ok(mut p) = s.pool.lock() {
                        p.mark_writable(slot_idx);
                    }
                }
            } else if let Ok(px) = readback_frame_region(renderer, frame, s.ox, s.oy, s.w, s.h) {
                s.last_sent = Instant::now();
                let _ = s.mem_tx.try_send(px);
                let _ = s.ctrl_tx.send(PwCtrl::Trigger);
            }
        }
    }
}

impl AsFd for ScreenCastHost {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.efd.as_fd()
    }
}

fn wake(fd: RawFd) {
    let _ = unsafe { rustix::io::write(BorrowedFd::borrow_raw(fd), &1u64.to_ne_bytes()) };
}

struct BufAllocState {
    width: u32,
    height: u32,
    dmabuf_stride: u32,
    dmabuf_slots: Vec<OwnedFd>,
    using_dmabuf: Arc<AtomicBool>,
    pool: Arc<Mutex<DmaBufPool>>,
    buf_to_slot: Rc<RefCell<HashMap<usize, usize>>>,
    held_bufs: Rc<RefCell<HashMap<usize, usize>>>,
    owned_dmabufs: HashMap<usize, (usize, OwnedFd)>,
    owned_memfds: HashMap<usize, (OwnedFd, *mut c_void, usize)>,
}

impl BufAllocState {
    fn next_free_dmabuf_slot(&self) -> Option<usize> {
        (0..self.dmabuf_slots.len())
            .find(|&idx| !self.owned_dmabufs.values().any(|&(used, _)| used == idx))
    }
}

impl Drop for BufAllocState {
    fn drop(&mut self) {
        for (_, (_, ptr, len)) in self.owned_memfds.drain() {
            if !ptr.is_null() {
                unsafe {
                    let _ = munmap(ptr, len);
                }
            }
        }
    }
}

unsafe extern "C" fn on_pw_add_buffer(data: *mut c_void, buffer: *mut pw::sys::pw_buffer) {
    let state = unsafe { &mut *data.cast::<BufAllocState>() };
    let spa_buf = unsafe { (*buffer).buffer };
    if spa_buf.is_null() || unsafe { (*spa_buf).n_datas } == 0 {
        return;
    }
    let d = unsafe { (*spa_buf).datas };
    let allowed_mask = unsafe { (*d).type_ };
    let key = buffer as usize;

    let wants_dmabuf = state.using_dmabuf.load(Ordering::Relaxed)
        && (allowed_mask == 0 || (allowed_mask & (1 << SPA_DATA_DmaBuf)) != 0);

    if wants_dmabuf
        && let Some(slot_idx) = state.next_free_dmabuf_slot()
        && let Ok(cloned) = state.dmabuf_slots[slot_idx].try_clone()
    {
        let stride = state.dmabuf_stride;
        let total = stride.saturating_mul(state.height);
        let raw = cloned.into_raw_fd();
        unsafe {
            (*d).type_ = SPA_DATA_DmaBuf;
            (*d).flags = SPA_DATA_FLAG_READABLE;
            (*d).fd = i64::from(raw);
            (*d).data = ptr::null_mut();
            (*d).mapoffset = 0;
            (*d).maxsize = total;
            if !(*d).chunk.is_null() {
                (*(*d).chunk).offset = 0;
                (*(*d).chunk).stride = stride as i32;
                (*(*d).chunk).size = total;
                (*(*d).chunk).flags = 0;
            }
        }
        state
            .owned_dmabufs
            .insert(key, (slot_idx, unsafe { OwnedFd::from_raw_fd(raw) }));
        state.buf_to_slot.borrow_mut().insert(key, slot_idx);
        if let Ok(mut p) = state.pool.lock() {
            p.register_slot(slot_idx);
        }
        info!(
            key,
            slot_idx, allowed_mask, raw, stride, total, "PW add_buffer DMA-BUF"
        );
        return;
    }

    if allowed_mask != 0 && (allowed_mask & (1 << SPA_DATA_MemFd)) == 0 {
        warn!(
            key,
            allowed_mask, "PW add_buffer requested unsupported data type"
        );
        return;
    }

    if state.using_dmabuf.swap(false, Ordering::Relaxed)
        && let Ok(mut p) = state.pool.lock()
    {
        p.reset();
    }

    let stride = state.width.saturating_mul(4);
    let total = stride.saturating_mul(state.height);
    if let Ok(mfd) = memfd_create(
        "noir-pw-shm",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    ) && ftruncate(&mfd, u64::from(total)).is_ok()
    {
        let _ = fcntl_add_seals(&mfd, SealFlags::SHRINK);
        let raw = mfd.as_raw_fd();
        let Ok(ptr) = (unsafe {
            mmap(
                ptr::null_mut(),
                total as usize,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &mfd,
                0,
            )
        }) else {
            warn!(key, total, "PW add_buffer MemFd mmap failed");
            return;
        };
        unsafe {
            (*d).type_ = SPA_DATA_MemFd;
            (*d).flags = SPA_DATA_FLAG_READWRITE | SPA_DATA_FLAG_MAPPABLE;
            (*d).fd = i64::from(raw);
            (*d).data = ptr;
            (*d).mapoffset = 0;
            (*d).maxsize = total;
            if !(*d).chunk.is_null() {
                (*(*d).chunk).offset = 0;
                (*(*d).chunk).stride = stride as i32;
                (*(*d).chunk).size = 0;
                (*(*d).chunk).flags = 0;
            }
        }
        info!(key, allowed_mask, stride, total, "PW add_buffer MemFd");
        state.owned_memfds.insert(key, (mfd, ptr, total as usize));
    } else {
        warn!(key, total, "PW add_buffer MemFd allocation failed");
    }
}

unsafe extern "C" fn on_pw_remove_buffer(data: *mut c_void, buffer: *mut pw::sys::pw_buffer) {
    let state = unsafe { &mut *data.cast::<BufAllocState>() };
    let key = buffer as usize;
    state.buf_to_slot.borrow_mut().remove(&key);
    if let Some((slot_idx, _fd)) = state.owned_dmabufs.remove(&key) {
        state.held_bufs.borrow_mut().remove(&slot_idx);
        if let Ok(mut p) = state.pool.lock() {
            p.unregister_slot(slot_idx);
        }
    }
    if let Some((_mfd, ptr, len)) = state.owned_memfds.remove(&key)
        && !ptr.is_null()
    {
        unsafe {
            let _ = munmap(ptr, len);
        }
    }
}

fn push_pad8(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(8) {
        buf.push(0);
    }
}

fn push_prop_scalar(buf: &mut Vec<u8>, key: u32, spa_type: u32, val: u32) {
    buf.extend_from_slice(&key.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
    buf.extend_from_slice(&4u32.to_ne_bytes());
    buf.extend_from_slice(&spa_type.to_ne_bytes());
    buf.extend_from_slice(&val.to_ne_bytes());
    push_pad8(buf);
}

fn push_prop_choice_int(buf: &mut Vec<u8>, key: u32, choice_type: u32, vals: &[i32]) {
    let body_size = (16 + vals.len() * 4) as u32;
    buf.extend_from_slice(&key.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
    buf.extend_from_slice(&body_size.to_ne_bytes());
    buf.extend_from_slice(&SPA_TYPE_Choice.to_ne_bytes());
    buf.extend_from_slice(&choice_type.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
    buf.extend_from_slice(&4u32.to_ne_bytes());
    buf.extend_from_slice(&SPA_TYPE_Int.to_ne_bytes());
    for &v in vals {
        buf.extend_from_slice(&v.to_ne_bytes());
    }
    push_pad8(buf);
}

fn build_format_pod(w: u32, h: u32, fps: u32, modifier: Option<(u64, bool)>) -> Vec<u8> {
    let default_fps = fps.clamp(1, 60);
    let mut properties = vec![
        Property::new(
            libspa::sys::SPA_FORMAT_mediaType,
            Value::Id(libspa::utils::Id(SPA_MEDIA_TYPE_video)),
        ),
        Property::new(
            libspa::sys::SPA_FORMAT_mediaSubtype,
            Value::Id(libspa::utils::Id(SPA_MEDIA_SUBTYPE_raw)),
        ),
        Property::new(
            SPA_FORMAT_VIDEO_format,
            Value::Choice(ChoiceValue::Id(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: libspa::utils::Id(VideoFormat::BGRx.as_raw()),
                    alternatives: vec![
                        libspa::utils::Id(VideoFormat::BGRx.as_raw()),
                        libspa::utils::Id(VideoFormat::BGRA.as_raw()),
                    ],
                },
            ))),
        ),
        Property::new(
            SPA_FORMAT_VIDEO_size,
            Value::Rectangle(Rectangle {
                width: w,
                height: h,
            }),
        ),
        Property::new(
            SPA_FORMAT_VIDEO_framerate,
            Value::Fraction(Fraction { num: 0, denom: 1 }),
        ),
        Property::new(
            SPA_FORMAT_VIDEO_maxFramerate,
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction {
                        num: default_fps,
                        denom: 1,
                    },
                    min: Fraction { num: 1, denom: 1 },
                    max: Fraction {
                        num: fps.max(1),
                        denom: 1,
                    },
                },
            ))),
        ),
    ];
    if let Some((m, dont_fixate)) = modifier {
        let flags = if dont_fixate {
            SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE
        } else {
            SPA_POD_PROP_FLAG_MANDATORY
        };
        properties.push(Property {
            key: SPA_FORMAT_VIDEO_modifier,
            flags: PropertyFlags::from_bits_retain(flags),
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: m as i64,
                    alternatives: vec![m as i64],
                },
            ))),
        });
    }
    let fobj = Object {
        type_: SPA_TYPE_OBJECT_Format,
        id: SPA_PARAM_EnumFormat,
        properties,
    };
    let mut fb = Vec::new();
    PodSerializer::serialize(std::io::Cursor::new(&mut fb), &Value::Object(fobj)).unwrap();
    fb
}

fn build_buffers_pod(h: u32, stride: u32, dmabuf: bool, dmabuf_slot_count: usize) -> Vec<u8> {
    let data_type = if dmabuf {
        ((1u32 << SPA_DATA_DmaBuf) | (1u32 << SPA_DATA_MemFd)) as i32
    } else {
        (1u32 << SPA_DATA_MemFd) as i32
    };
    let (default_bufs, min_bufs, max_bufs) = if dmabuf {
        let max_n = dmabuf_slot_count.max(1) as i32;
        let min_n = max_n.min(2);
        (max_n, min_n, max_n)
    } else {
        (4, 2, 8)
    };
    let total = (stride.saturating_mul(h)) as i32;
    info!(
        dmabuf,
        min_bufs, default_bufs, max_bufs, stride, total, data_type, "PW emitting SPA_PARAM_Buffers"
    );

    let mut b = Vec::with_capacity(176);
    b.extend_from_slice(&0u32.to_ne_bytes());
    b.extend_from_slice(&SPA_TYPE_Object.to_ne_bytes());
    b.extend_from_slice(&SPA_TYPE_OBJECT_ParamBuffers.to_ne_bytes());
    b.extend_from_slice(&SPA_PARAM_Buffers.to_ne_bytes());

    push_prop_choice_int(
        &mut b,
        SPA_PARAM_BUFFERS_buffers,
        SPA_CHOICE_Range,
        &[default_bufs, min_bufs, max_bufs],
    );
    push_prop_scalar(&mut b, SPA_PARAM_BUFFERS_blocks, SPA_TYPE_Int, 1);
    if !dmabuf {
        push_prop_scalar(&mut b, SPA_PARAM_BUFFERS_size, SPA_TYPE_Int, total as u32);
        push_prop_scalar(&mut b, SPA_PARAM_BUFFERS_stride, SPA_TYPE_Int, stride);
    }
    push_prop_choice_int(
        &mut b,
        SPA_PARAM_BUFFERS_dataType,
        SPA_CHOICE_Flags,
        &[data_type],
    );

    let obj_size = (b.len() - 8) as u32;
    b[0..4].copy_from_slice(&obj_size.to_ne_bytes());
    b
}

fn build_meta_header_pod() -> Vec<u8> {
    let mut b = Vec::with_capacity(64);
    b.extend_from_slice(&0u32.to_ne_bytes());
    b.extend_from_slice(&SPA_TYPE_Object.to_ne_bytes());
    b.extend_from_slice(&SPA_TYPE_OBJECT_ParamMeta.to_ne_bytes());
    b.extend_from_slice(&SPA_PARAM_Meta.to_ne_bytes());

    push_prop_scalar(&mut b, SPA_PARAM_META_type, SPA_TYPE_Id, SPA_META_Header);
    push_prop_scalar(
        &mut b,
        SPA_PARAM_META_size,
        SPA_TYPE_Int,
        size_of::<spa_meta_header>() as u32,
    );

    let obj_size = (b.len() - 8) as u32;
    b[0..4].copy_from_slice(&obj_size.to_ne_bytes());
    b
}

unsafe fn stamp_meta_header(spa_buf: *mut libspa::sys::spa_buffer, seq: u64) {
    let hdr = unsafe {
        spa_buffer_find_meta_data(spa_buf, SPA_META_Header, size_of::<spa_meta_header>())
            .cast::<spa_meta_header>()
    };
    if !hdr.is_null() {
        unsafe {
            (*hdr).pts = -1;
            (*hdr).dts_offset = 0;
            (*hdr).flags = 0;
            (*hdr).seq = seq;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_pw(
    w: u32,
    h: u32,
    fps: u32,
    dmabuf_slots: Vec<OwnedFd>,
    dmabuf_stride: u32,
    modifier: u64,
    using_dmabuf: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    pool: Arc<Mutex<DmaBufPool>>,
    mem_rx: mpsc::Receiver<Vec<u8>>,
    ctrl_rx: pw::channel::Receiver<PwCtrl>,
) -> Result<(u32, JoinHandle<()>), String> {
    let (ntx, nrx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(String::from("noir-pw-sc"))
        .spawn(move || {
            pw::init();
            let Ok(mainloop) = pw::main_loop::MainLoopRc::new(None) else {
                let _ = ntx.send(Err("PipeWire main loop creation failed".into()));
                return;
            };
            let Ok(context) = pw::context::ContextRc::new(&mainloop, None) else {
                let _ = ntx.send(Err("PipeWire context creation failed".into()));
                return;
            };
            let Ok(core) = context.connect_rc(None) else {
                let _ = ntx.send(Err("PipeWire daemon connection failed".into()));
                return;
            };
            let core_listener = core
                .add_listener_local()
                .error(|id, seq, res, message| {
                    warn!(id, seq, res, message, "PW core error");
                })
                .register();
            let props = pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
                *pw::keys::MEDIA_CLASS => "Video/Source"
            };
            let Ok(stream) = pw::stream::StreamBox::new(&core, "noir-screencast", props) else {
                let _ = ntx.send(Err("PipeWire stream creation failed".into()));
                return;
            };

            let stream_raw = stream.as_raw_ptr() as usize;
            let streaming_ctrl = streaming.clone();
            let ctrl_attach = ctrl_rx.attach(mainloop.loop_(), {
                let ml = mainloop.clone();
                move |msg| match msg {
                    PwCtrl::Trigger => {
                        if streaming_ctrl.load(Ordering::Relaxed) {
                            let res = unsafe {
                                pw::sys::pw_stream_trigger_process(
                                    stream_raw as *mut pw::sys::pw_stream,
                                )
                            };
                            if res < 0 {
                                debug!(res, "pw_stream_trigger_process returned error");
                            }
                        }
                    }
                    PwCtrl::Stop => ml.quit(),
                }
            });

            let dmabuf_slot_count = dmabuf_slots.len();
            let has_dmabuf = dmabuf_slot_count > 0;
            let buf_to_slot: Rc<RefCell<HashMap<usize, usize>>> =
                Rc::new(RefCell::new(HashMap::new()));
            let held_bufs: Rc<RefCell<HashMap<usize, usize>>> =
                Rc::new(RefCell::new(HashMap::new()));

            let mut alloc_state = Box::new(BufAllocState {
                width: w,
                height: h,
                dmabuf_stride,
                dmabuf_slots,
                using_dmabuf: using_dmabuf.clone(),
                pool: pool.clone(),
                buf_to_slot: buf_to_slot.clone(),
                held_bufs: held_bufs.clone(),
                owned_dmabufs: HashMap::new(),
                owned_memfds: HashMap::new(),
            });
            let mut hook = Box::new(unsafe { std::mem::zeroed::<spa_hook>() });
            let mut events = unsafe { std::mem::zeroed::<pw::sys::pw_stream_events>() };
            events.version = pw::sys::PW_VERSION_STREAM_EVENTS;
            events.add_buffer = Some(on_pw_add_buffer);
            events.remove_buffer = Some(on_pw_remove_buffer);
            let events = Box::new(events);
            unsafe {
                pw::sys::pw_stream_add_listener(
                    stream.as_raw_ptr(),
                    hook.as_mut(),
                    events.as_ref(),
                    alloc_state.as_mut() as *mut BufAllocState as *mut c_void,
                );
            }

            let sent_node_id = Arc::new(AtomicBool::new(false));
            let fixated = AtomicBool::new(false);
            let logged_first_frame = AtomicBool::new(false);
            let frame_seq = Cell::new(0u64);
            let latest_mem: RefCell<Option<Vec<u8>>> = RefCell::new(None);

            let sent_cb = sent_node_id.clone();
            let ntx_cb = ntx.clone();
            let streaming_state = streaming.clone();
            let pool_param = pool.clone();
            let pool_proc = pool.clone();
            let dmabuf_param = using_dmabuf.clone();
            let dmabuf_proc = using_dmabuf.clone();
            let buf_to_slot_proc = buf_to_slot.clone();
            let held_proc = held_bufs.clone();

            let stream_listener = stream
                .add_local_listener_with_user_data(())
                .state_changed(move |st, _, old, ns| {
                    let is_streaming = matches!(ns, pw::stream::StreamState::Streaming);
                    streaming_state.store(is_streaming, Ordering::Relaxed);
                    if is_streaming {
                        let ptr = st.as_raw_ptr();
                        let is_driving = unsafe { pw::sys::pw_stream_is_driving(ptr) };
                        let trig = unsafe { pw::sys::pw_stream_trigger_process(ptr) };
                        info!(?old, is_driving, trig, "PW stream entered Streaming");
                    } else {
                        info!(?old, ?ns, "PW stream state changed");
                    }
                    if matches!(
                        ns,
                        pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming
                    ) && !sent_cb.swap(true, Ordering::Relaxed)
                    {
                        let _ = ntx_cb.send(Ok(st.node_id()));
                    } else if let pw::stream::StreamState::Error(m) = ns {
                        warn!("PW stream error: {m}");
                        if !sent_cb.swap(true, Ordering::Relaxed) {
                            let _ = ntx_cb.send(Err(m.to_string()));
                        }
                    }
                })
                .param_changed(move |st, _, id, pod| {
                    if id != SPA_PARAM_Format {
                        return;
                    }
                    let Some(pod) = pod else {
                        dmabuf_param.store(false, Ordering::Relaxed);
                        fixated.store(false, Ordering::Relaxed);
                        if let Ok(mut p) = pool_param.lock() {
                            p.reset();
                        }
                        return;
                    };

                    let mod_prop = unsafe {
                        spa_pod_find_prop(pod.as_raw_ptr(), ptr::null(), SPA_FORMAT_VIDEO_modifier)
                    };
                    let has_mod = has_dmabuf && !mod_prop.is_null();
                    let dont_fixate = has_mod
                        && unsafe { ((*mod_prop).flags & SPA_POD_PROP_FLAG_DONT_FIXATE) != 0 };

                    if dont_fixate && !fixated.swap(true, Ordering::Relaxed) {
                        info!(
                            modifier = format!("{modifier:#x}"),
                            "PW fixating DMA-BUF modifier"
                        );
                        let fix_fmt_bytes = build_format_pod(w, h, fps, Some((modifier, false)));
                        let shm_fmt_bytes = build_format_pod(w, h, fps, None);
                        if let Err(e) = st.update_params(&mut [
                            libspa::pod::Pod::from_bytes(&fix_fmt_bytes).unwrap(),
                            libspa::pod::Pod::from_bytes(&shm_fmt_bytes).unwrap(),
                        ]) {
                            warn!(?e, "PW update_params (fixate) failed");
                        }
                        return;
                    }

                    let mut vinfo = VideoInfoRaw::new();
                    if vinfo.parse(pod).is_err() {
                        warn!("PW param_changed SPA_PARAM_Format failed to parse VideoInfoRaw");
                        return;
                    }

                    let neg_dmabuf = has_mod && !dont_fixate;
                    info!(
                        format = ?vinfo.format(),
                        size = ?vinfo.size(),
                        modifier = format!("{:#x}", vinfo.modifier()),
                        neg_dmabuf,
                        dont_fixate,
                        "PW param_changed Format"
                    );
                    dmabuf_param.store(neg_dmabuf, Ordering::Relaxed);
                    if !neg_dmabuf && let Ok(mut p) = pool_param.lock() {
                        p.reset();
                    }
                    let stride = if neg_dmabuf { dmabuf_stride } else { w * 4 };
                    let buf_pod_bytes = build_buffers_pod(h, stride, neg_dmabuf, dmabuf_slot_count);
                    let meta_hdr_bytes = build_meta_header_pod();
                    if let Err(e) = st.update_params(&mut [
                        libspa::pod::Pod::from_bytes(&buf_pod_bytes).unwrap(),
                        libspa::pod::Pod::from_bytes(&meta_hdr_bytes).unwrap(),
                    ]) {
                        warn!(?e, "PW update_params (Buffers + Meta) failed");
                    }
                })
                .process(move |st, _| {
                    let stream_ptr = st.as_raw_ptr();
                    if dmabuf_proc.load(Ordering::Relaxed) {
                        loop {
                            let dequeued = unsafe { pw::sys::pw_stream_dequeue_buffer(stream_ptr) };
                            if dequeued.is_null() {
                                break;
                            }
                            let key = dequeued as usize;
                            let slot_opt = buf_to_slot_proc.borrow().get(&key).copied();
                            if let Some(slot_idx) = slot_opt {
                                held_proc.borrow_mut().insert(slot_idx, key);
                                if let Ok(mut p) = pool_proc.lock() {
                                    p.mark_writable(slot_idx);
                                }
                            } else {
                                unsafe {
                                    let spa_buf = (*dequeued).buffer;
                                    if !spa_buf.is_null() && (*spa_buf).n_datas > 0 {
                                        let chunk = (*(*spa_buf).datas).chunk;
                                        if !chunk.is_null() {
                                            (*chunk).offset = 0;
                                            (*chunk).size = 0;
                                            (*chunk).flags = 0;
                                        }
                                    }
                                    let _ = pw::sys::pw_stream_queue_buffer(stream_ptr, dequeued);
                                }
                            }
                        }

                        let ready_slot = pool_proc.lock().ok().and_then(|mut p| p.take_ready());
                        if let Some(slot_idx) = ready_slot
                            && let Some(buf_key) = held_proc.borrow_mut().remove(&slot_idx)
                        {
                            let buf = buf_key as *mut pw::sys::pw_buffer;
                            let size = dmabuf_stride.saturating_mul(h);
                            let seq = frame_seq.get();
                            frame_seq.set(seq.wrapping_add(1));
                            unsafe {
                                let spa_buf = (*buf).buffer;
                                if !spa_buf.is_null() && (*spa_buf).n_datas > 0 {
                                    stamp_meta_header(spa_buf.cast(), seq);
                                    let chunk = (*(*spa_buf).datas).chunk;
                                    if !chunk.is_null() {
                                        (*chunk).offset = 0;
                                        (*chunk).stride = dmabuf_stride as i32;
                                        (*chunk).size = size;
                                        (*chunk).flags = 0;
                                    }
                                }
                                let _ = pw::sys::pw_stream_queue_buffer(stream_ptr, buf);
                            }
                            if !logged_first_frame.swap(true, Ordering::Relaxed) {
                                info!(
                                    slot_idx,
                                    stride = dmabuf_stride,
                                    size,
                                    "PW queued first DMA-BUF frame"
                                );
                            }
                        }
                        return;
                    }

                    while let Ok(px) = mem_rx.try_recv() {
                        *latest_mem.borrow_mut() = Some(px);
                    }
                    let buf = unsafe { pw::sys::pw_stream_dequeue_buffer(stream_ptr) };
                    if buf.is_null() {
                        return;
                    }
                    let mut queued_real = false;
                    let seq = frame_seq.get();
                    unsafe {
                        let spa_buf = (*buf).buffer;
                        if !spa_buf.is_null() && (*spa_buf).n_datas > 0 {
                            let d = (*spa_buf).datas;
                            let chunk = (*d).chunk;
                            if let Some(ref px) = *latest_mem.borrow()
                                && !(*d).data.is_null()
                            {
                                stamp_meta_header(spa_buf.cast(), seq);
                                frame_seq.set(seq.wrapping_add(1));
                                let n = ((*d).maxsize as usize).min(px.len());
                                ptr::copy_nonoverlapping(px.as_ptr(), (*d).data.cast::<u8>(), n);
                                if !chunk.is_null() {
                                    (*chunk).offset = 0;
                                    (*chunk).stride = (w * 4) as i32;
                                    (*chunk).size = n as u32;
                                    (*chunk).flags = 0;
                                }
                                queued_real = true;
                            } else if !chunk.is_null() {
                                (*chunk).offset = 0;
                                (*chunk).size = 0;
                                (*chunk).flags = 0;
                            }
                        }
                        let _ = pw::sys::pw_stream_queue_buffer(stream_ptr, buf);
                    }
                    if queued_real && !logged_first_frame.swap(true, Ordering::Relaxed) {
                        info!(w, h, "PW queued first MemFd frame");
                    }
                })
                .register();

            let stream_flags = pw::stream::StreamFlags::from_bits_retain(
                pw::sys::pw_stream_flags_PW_STREAM_FLAG_DRIVER
                    | pw::sys::pw_stream_flags_PW_STREAM_FLAG_ALLOC_BUFFERS,
            );
            let shm_fmt_bytes = build_format_pod(w, h, fps, None);
            let connect_res = if has_dmabuf {
                let dma_fmt_bytes = build_format_pod(w, h, fps, Some((modifier, true)));
                stream.connect(
                    Direction::Output,
                    None,
                    stream_flags,
                    &mut [
                        libspa::pod::Pod::from_bytes(&dma_fmt_bytes).unwrap(),
                        libspa::pod::Pod::from_bytes(&shm_fmt_bytes).unwrap(),
                    ],
                )
            } else {
                stream.connect(
                    Direction::Output,
                    None,
                    stream_flags,
                    &mut [libspa::pod::Pod::from_bytes(&shm_fmt_bytes).unwrap()],
                )
            };

            if let Err(e) = connect_res {
                if !sent_node_id.swap(true, Ordering::Relaxed) {
                    let _ = ntx.send(Err(format!("PipeWire stream connect failed: {e}")));
                }
            } else {
                mainloop.run();
            }

            streaming.store(false, Ordering::Relaxed);
            drop(ctrl_attach);
            held_bufs.borrow_mut().clear();
            unsafe {
                let _ = pw::sys::pw_stream_disconnect(stream.as_raw_ptr());
            }
            drop(stream_listener);
            drop(stream);
            drop(core_listener);
            drop(events);
            drop(hook);
            drop(alloc_state);
        })
        .map_err(|e| format!("Failed spawning PipeWire thread: {e}"))?;

    match nrx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(nid)) => Ok((nid, handle)),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => Err(String::from("PW timeout")),
    }
}

fn ov<'a>(v: impl Into<Variant<'a>>) -> OwnedVariant {
    OwnedVariant::try_from(v.into()).expect("variant to owned")
}

struct DbusSt {
    next_s: u32,
    next_st: u32,
    map: HashMap<u32, String>,
    regions: HashMap<u32, [u32; 4]>,
    output_name: String,
    make: String,
    model: String,
    serial: String,
    w: u32,
    h: u32,
    fps: u32,
    windows: Vec<IntrospectWindow>,
    tx: mpsc::Sender<ScCmd>,
    wake: RawFd,
}

struct MutterSc {
    st: Arc<Mutex<DbusSt>>,
}
#[interface(name = "org.gnome.Mutter.ScreenCast")]
impl MutterSc {
    #[zbus(property)]
    async fn version(&self) -> i32 {
        4
    }
    async fn create_session(
        &self,
        _properties: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let id = {
            let mut g = self.st.lock().unwrap();
            let i = g.next_s;
            g.next_s += 1;
            i
        };
        let path = format!("/org/gnome/Mutter/ScreenCast/Session/u{id}");
        server
            .at(
                path.as_str(),
                MutterSess {
                    id,
                    st: self.st.clone(),
                },
            )
            .await?;
        Ok(ObjectPath::try_from(path).unwrap().into())
    }
}

struct MutterSess {
    id: u32,
    st: Arc<Mutex<DbusSt>>,
}
#[interface(name = "org.gnome.Mutter.ScreenCast.Session")]
impl MutterSess {
    async fn start(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let (tx, rx) = mpsc::channel();
        let (wfd, sp) = {
            let g = self.st.lock().unwrap();
            let sp = g
                .map
                .get(&self.id)
                .cloned()
                .ok_or_else(|| zbus::fdo::Error::Failed("no stream".into()))?;
            let region = g.regions.get(&self.id).copied();
            let _ = g.tx.send(ScCmd::Start {
                sid: self.id,
                w: g.w,
                h: g.h,
                fps: g.fps,
                region,
                reply: tx,
            });
            (g.wake, sp)
        };
        wake(wfd);
        let nid = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| zbus::fdo::Error::Failed("timeout".into()))?
            .map_err(zbus::fdo::Error::Failed)?;
        if let Ok(iface) = server.interface::<_, MutterStr>(sp.as_str()).await {
            let _ = MutterStr::pipe_wire_stream_added(iface.signal_emitter(), nid).await;
        }
        Ok(())
    }
    async fn stop(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let (sp, wfd) = {
            let mut g = self.st.lock().unwrap();
            let sp = g.map.remove(&self.id);
            g.regions.remove(&self.id);
            let _ = g.tx.send(ScCmd::Stop { sid: self.id });
            (sp, g.wake)
        };
        wake(wfd);
        let sess_path = format!("/org/gnome/Mutter/ScreenCast/Session/u{}", self.id);
        if let Ok(iface) = server.interface::<_, MutterSess>(sess_path.as_str()).await {
            let _ = MutterSess::closed(iface.signal_emitter()).await;
        }
        if let Some(stream_path) = sp {
            let _ = server.remove::<MutterStr, _>(stream_path.as_str()).await;
        }
        let _ = server.remove::<MutterSess, _>(sess_path.as_str()).await;
        Ok(())
    }
    async fn record_monitor(
        &self,
        _connector: String,
        _properties: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let path = {
            let mut g = self.st.lock().unwrap();
            let i = g.next_st;
            g.next_st += 1;
            let p = format!("/org/gnome/Mutter/ScreenCast/Stream/u{i}");
            g.map.insert(self.id, p.clone());
            g.regions.remove(&self.id);
            p
        };
        server.at(path.as_str(), MutterStr).await?;
        Ok(ObjectPath::try_from(path).unwrap().into())
    }
    async fn record_window(
        &self,
        _properties: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let path = {
            let mut g = self.st.lock().unwrap();
            let i = g.next_st;
            g.next_st += 1;
            let p = format!("/org/gnome/Mutter/ScreenCast/Stream/u{i}");
            g.map.insert(self.id, p.clone());
            g.regions.remove(&self.id);
            p
        };
        server.at(path.as_str(), MutterStr).await?;
        Ok(ObjectPath::try_from(path).unwrap().into())
    }
    async fn record_area(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        _properties: HashMap<String, OwnedVariant>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let path = {
            let mut g = self.st.lock().unwrap();
            let i = g.next_st;
            g.next_st += 1;
            let p = format!("/org/gnome/Mutter/ScreenCast/Stream/u{i}");
            g.map.insert(self.id, p.clone());
            if width > 0 && height > 0 {
                g.regions.insert(
                    self.id,
                    [
                        x.max(0) as u32,
                        y.max(0) as u32,
                        width as u32,
                        height as u32,
                    ],
                );
            } else {
                g.regions.remove(&self.id);
            }
            p
        };
        server.at(path.as_str(), MutterStr).await?;
        Ok(ObjectPath::try_from(path).unwrap().into())
    }
    #[zbus(signal)]
    async fn closed(context: &SignalEmitter<'_>) -> zbus::Result<()>;
}
struct MutterStr;
#[interface(name = "org.gnome.Mutter.ScreenCast.Stream")]
impl MutterStr {
    #[zbus(signal)]
    async fn pipe_wire_stream_added(context: &SignalEmitter<'_>, node_id: u32) -> zbus::Result<()>;
}

type MutterMode = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedVariant>,
);
type MutterMonitorSpec = (String, String, String, String);
type MutterMonitor = (
    MutterMonitorSpec,
    Vec<MutterMode>,
    HashMap<String, OwnedVariant>,
);
type MutterLogicalMonitor = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<MutterMonitorSpec>,
    HashMap<String, OwnedVariant>,
);

struct MutterDisplayConfig {
    st: Arc<Mutex<DbusSt>>,
}
#[interface(name = "org.gnome.Mutter.DisplayConfig")]
impl MutterDisplayConfig {
    #[zbus(property)]
    async fn power_save_mode(&self) -> i32 {
        0
    }
    #[zbus(property)]
    async fn set_power_save_mode(&self, _mode: i32) {}

    async fn get_current_state(
        &self,
    ) -> (
        u32,
        Vec<MutterMonitor>,
        Vec<MutterLogicalMonitor>,
        HashMap<String, OwnedVariant>,
    ) {
        let g = self.st.lock().unwrap();
        let spec = (
            g.output_name.clone(),
            g.make.clone(),
            g.model.clone(),
            g.serial.clone(),
        );
        let mut mode_props = HashMap::new();
        mode_props.insert(String::from("is-current"), ov(true));
        mode_props.insert(String::from("is-preferred"), ov(true));
        let mode_id = format!("{}x{}@{}", g.w, g.h, g.fps);
        let modes = vec![(
            mode_id,
            g.w as i32,
            g.h as i32,
            f64::from(g.fps),
            1.0,
            vec![1.0],
            mode_props,
        )];
        let mut mon_props = HashMap::new();
        mon_props.insert(String::from("display-name"), ov(g.output_name.as_str()));
        mon_props.insert(String::from("is-builtin"), ov(false));
        let monitors = vec![(spec.clone(), modes, mon_props)];
        let logical = vec![(0, 0, 1.0, 0, true, vec![spec], HashMap::new())];
        let mut props = HashMap::new();
        props.insert(String::from("layout-mode"), ov(1u32));
        (1, monitors, logical, props)
    }

    #[zbus(signal)]
    async fn monitors_changed(context: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct ShellIntrospect {
    st: Arc<Mutex<DbusSt>>,
}
#[interface(name = "org.gnome.Shell.Introspect")]
impl ShellIntrospect {
    #[zbus(property)]
    async fn animations_enabled(&self) -> bool {
        true
    }
    #[zbus(property)]
    async fn version(&self) -> u32 {
        3
    }

    async fn get_windows(&self) -> HashMap<u64, HashMap<String, OwnedVariant>> {
        let g = self.st.lock().unwrap();
        let mut out = HashMap::with_capacity(g.windows.len());
        for w in &g.windows {
            let mut m = HashMap::new();
            m.insert(String::from("app-id"), ov(w.app_id.as_str()));
            m.insert(String::from("title"), ov(w.title.as_str()));
            m.insert(String::from("wm-class"), ov(w.app_id.as_str()));
            m.insert(String::from("client-type"), ov(0u32));
            m.insert(String::from("is-hidden"), ov(w.hidden));
            m.insert(String::from("has-focus"), ov(w.focused));
            m.insert(String::from("width"), ov(w.width));
            m.insert(String::from("height"), ov(w.height));
            out.insert(w.id, m);
        }
        out
    }

    #[zbus(signal)]
    async fn windows_changed(context: &SignalEmitter<'_>) -> zbus::Result<()>;
}
