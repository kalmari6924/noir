//! NVIDIA Reflex (`VK_NV_low_latency2`) raw Vulkan 1.4 interop + rolling wall-clock
//! FPS/latency telemetry that cleanly drops to `0 FPS` when nothing is updating.

use ash::vk;
use noir_core::config::ReflexMode;
use std::collections::VecDeque;
use std::ffi::{CStr, c_void};
use std::ptr;
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub const VK_NV_LOW_LATENCY_2_NAME: &CStr = c"VK_NV_low_latency2";
pub const VK_KHR_PRESENT_ID_NAME: &CStr = c"VK_KHR_present_id";
pub const VK_KHR_PRESENT_WAIT_NAME: &CStr = c"VK_KHR_present_wait";
pub const VK_KHR_INCREMENTAL_PRESENT_NAME: &CStr = c"VK_KHR_incremental_present";
pub const VK_KHR_PRESENT_MODE_FIFO_LATEST_READY_NAME: &CStr =
    c"VK_KHR_present_mode_fifo_latest_ready";

const S_TYPE_LATENCY_SLEEP_MODE_INFO_NV: vk::StructureType =
    vk::StructureType::from_raw(1000505000);
const S_TYPE_LATENCY_SLEEP_INFO_NV: vk::StructureType = vk::StructureType::from_raw(1000505001);
const S_TYPE_SET_LATENCY_MARKER_INFO_NV: vk::StructureType =
    vk::StructureType::from_raw(1000505002);
const S_TYPE_GET_LATENCY_MARKER_INFO_NV: vk::StructureType =
    vk::StructureType::from_raw(1000505003);
const S_TYPE_LATENCY_TIMINGS_FRAME_REPORT_NV: vk::StructureType =
    vk::StructureType::from_raw(1000505004);
pub const S_TYPE_LATENCY_SUBMISSION_PRESENT_ID_NV: vk::StructureType =
    vk::StructureType::from_raw(1000505005);
pub const S_TYPE_SWAPCHAIN_LATENCY_CREATE_INFO_NV: vk::StructureType =
    vk::StructureType::from_raw(1000505007);

const IDLE_ZERO_THRESHOLD: Duration = Duration::from_millis(650);
const FPS_WINDOW: Duration = Duration::from_secs(1);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkLatencySleepModeInfoNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub low_latency_mode: vk::Bool32,
    pub low_latency_boost: vk::Bool32,
    pub minimum_interval_us: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkLatencySleepInfoNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub signal_semaphore: vk::Semaphore,
    pub value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkSetLatencyMarkerInfoNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub present_id: u64,
    pub marker: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkGetLatencyMarkerInfoNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub timing_count: u32,
    pub p_timings: *mut VkLatencyTimingsFrameReportNV,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkLatencyTimingsFrameReportNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub present_id: u64,
    pub input_sample_time_us: u64,
    pub sim_start_time_us: u64,
    pub sim_end_time_us: u64,
    pub render_submit_start_time_us: u64,
    pub render_submit_end_time_us: u64,
    pub present_start_time_us: u64,
    pub present_end_time_us: u64,
    pub driver_start_time_us: u64,
    pub driver_end_time_us: u64,
    pub os_render_queue_start_time_us: u64,
    pub os_render_queue_end_time_us: u64,
    pub gpu_render_start_time_us: u64,
    pub gpu_render_end_time_us: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkLatencySubmissionPresentIdNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub present_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkSwapchainLatencyCreateInfoNV {
    pub s_type: vk::StructureType,
    pub p_next: *const c_void,
    pub latency_mode_enable: vk::Bool32,
}

#[derive(Clone, Copy, Debug)]
#[repr(u32)]
pub enum LatencyMarker {
    SimStart = 0,
    SimEnd = 1,
    RenderSubmitStart = 2,
    RenderSubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
    InputSample = 6,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LatencyStats {
    pub reflex_active: bool,
    pub frame_ms: f32,
    pub gpu_ms: f32,
    pub total_latency_ms: f32,
    pub fps: f32,
}

type PfnSetLatencySleepModeNV = unsafe extern "system" fn(
    vk::Device,
    vk::SwapchainKHR,
    *const VkLatencySleepModeInfoNV,
) -> vk::Result;
type PfnLatencySleepNV = unsafe extern "system" fn(
    vk::Device,
    vk::SwapchainKHR,
    *const VkLatencySleepInfoNV,
) -> vk::Result;
type PfnSetLatencyMarkerNV =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *const VkSetLatencyMarkerInfoNV);
type PfnGetLatencyTimingsNV =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *mut VkGetLatencyMarkerInfoNV);

struct ReflexFns {
    set_sleep_mode: PfnSetLatencySleepModeNV,
    sleep: PfnLatencySleepNV,
    set_marker: PfnSetLatencyMarkerNV,
    get_timings: PfnGetLatencyTimingsNV,
}

unsafe fn load_dev_fn<T: Copy>(
    instance: &ash::Instance,
    device: vk::Device,
    name: &CStr,
) -> Option<T> {
    let raw = unsafe { instance.get_device_proc_addr(device, name.as_ptr()) }?;
    Some(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn(), T>(&raw) })
}

pub struct ReflexController {
    fns: Option<ReflexFns>,
    sleep_semaphore: vk::Semaphore,
    sleep_value: u64,
    present_id: u64,
    mode: ReflexMode,
    warned_sleep_timeout: bool,
    frame_timestamps: VecDeque<Instant>,
    last_frame_start: Option<Instant>,
    stats: LatencyStats,
}

impl ReflexController {
    pub fn new(
        instance: &ash::Instance,
        device: &ash::Device,
        enabled: bool,
        mode: ReflexMode,
    ) -> Self {
        let fns = if enabled {
            let h = device.handle();
            unsafe {
                match (
                    load_dev_fn(instance, h, c"vkSetLatencySleepModeNV"),
                    load_dev_fn(instance, h, c"vkLatencySleepNV"),
                    load_dev_fn(instance, h, c"vkSetLatencyMarkerNV"),
                    load_dev_fn(instance, h, c"vkGetLatencyTimingsNV"),
                ) {
                    (Some(set_sleep_mode), Some(sleep), Some(set_marker), Some(get_timings)) => {
                        info!("Loaded VK_NV_low_latency2 (NVIDIA Reflex) entry points");
                        Some(ReflexFns {
                            set_sleep_mode,
                            sleep,
                            set_marker,
                            get_timings,
                        })
                    }
                    _ => {
                        warn!("VK_NV_low_latency2 enabled but entry points missing");
                        None
                    }
                }
            }
        } else {
            None
        };

        let sleep_semaphore = if fns.is_some() {
            let mut type_info = vk::SemaphoreTypeCreateInfo::default()
                .semaphore_type(vk::SemaphoreType::TIMELINE)
                .initial_value(0);
            unsafe {
                device
                    .create_semaphore(
                        &vk::SemaphoreCreateInfo::default().push_next(&mut type_info),
                        None,
                    )
                    .unwrap_or(vk::Semaphore::null())
            }
        } else {
            vk::Semaphore::null()
        };

        let reflex_active =
            fns.is_some() && sleep_semaphore != vk::Semaphore::null() && mode != ReflexMode::Off;
        Self {
            fns,
            sleep_semaphore,
            sleep_value: 0,
            present_id: 1,
            mode,
            warned_sleep_timeout: false,
            frame_timestamps: VecDeque::with_capacity(512),
            last_frame_start: None,
            stats: LatencyStats {
                reflex_active,
                ..Default::default()
            },
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.fns.is_some()
            && self.sleep_semaphore != vk::Semaphore::null()
            && self.mode != ReflexMode::Off
    }

    #[inline]
    pub fn set_mode_only(&mut self, mode: ReflexMode) {
        self.mode = mode;
        self.warned_sleep_timeout = false;
        self.stats.reflex_active = self.is_enabled();
    }

    /// Records a rendered frame and updates rolling FPS/frame-time stats.
    pub fn next_frame(&mut self) -> u64 {
        let now = Instant::now();
        if let Some(prev) = self.last_frame_start.replace(now) {
            let dt = now.duration_since(prev);
            if dt >= IDLE_ZERO_THRESHOLD {
                self.frame_timestamps.clear();
                self.stats.frame_ms = 0.0;
            } else {
                let dt_ms = dt.as_secs_f32() * 1000.0;
                if self.stats.frame_ms <= 0.001 {
                    self.stats.frame_ms = dt_ms;
                } else {
                    self.stats.frame_ms = self.stats.frame_ms * 0.85 + dt_ms * 0.15;
                }
            }
        }

        self.frame_timestamps.push_back(now);
        self.prune_window(now);
        self.recompute_fps(now);

        self.present_id = self.present_id.wrapping_add(1).max(1);
        self.present_id
    }

    fn prune_window(&mut self, now: Instant) {
        while self
            .frame_timestamps
            .front()
            .is_some_and(|&t| now.duration_since(t) > FPS_WINDOW)
        {
            self.frame_timestamps.pop_front();
        }
    }

    fn recompute_fps(&mut self, now: Instant) {
        let count = self.frame_timestamps.len();
        if count <= 1 {
            self.stats.fps = if count == 1 { 1.0 } else { 0.0 };
            return;
        }
        let span = now
            .duration_since(*self.frame_timestamps.front().unwrap())
            .as_secs_f32();
        self.stats.fps = if span >= 0.02 {
            (count as f32 - 1.0) / span
        } else {
            self.stats.fps
        };
    }

    /// Returns `true` when transitioning from active telemetry to `0 FPS` after idleness.
    pub fn check_idle_zero(&mut self) -> bool {
        let now = Instant::now();
        let Some(last) = self.last_frame_start else {
            return false;
        };
        if now.duration_since(last) >= IDLE_ZERO_THRESHOLD
            && (self.stats.fps > 0.0
                || self.stats.frame_ms > 0.0
                || !self.frame_timestamps.is_empty())
        {
            self.frame_timestamps.clear();
            self.stats.fps = 0.0;
            self.stats.frame_ms = 0.0;
            self.stats.gpu_ms = 0.0;
            self.stats.total_latency_ms = 0.0;
            return true;
        }
        false
    }

    #[inline]
    pub fn has_nonzero_fps(&self) -> bool {
        self.stats.fps > 0.0 || !self.frame_timestamps.is_empty()
    }

    pub fn apply_mode(
        &mut self,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
        mode: ReflexMode,
    ) {
        self.mode = mode;
        self.warned_sleep_timeout = false;
        self.stats.reflex_active = self.is_enabled();
        let Some(ref fns) = self.fns else { return };
        let info = VkLatencySleepModeInfoNV {
            s_type: S_TYPE_LATENCY_SLEEP_MODE_INFO_NV,
            p_next: ptr::null(),
            low_latency_mode: vk::Bool32::from(mode != ReflexMode::Off),
            low_latency_boost: vk::Bool32::from(mode == ReflexMode::Boost),
            minimum_interval_us: 0,
        };
        unsafe {
            let _ = (fns.set_sleep_mode)(device.handle(), swapchain, &info);
        }
    }

    pub fn sleep(&mut self, device: &ash::Device, swapchain: vk::SwapchainKHR) {
        if self.mode == ReflexMode::Off || self.sleep_semaphore == vk::Semaphore::null() {
            return;
        }
        let Some(ref fns) = self.fns else { return };
        self.sleep_value += 1;
        let info = VkLatencySleepInfoNV {
            s_type: S_TYPE_LATENCY_SLEEP_INFO_NV,
            p_next: ptr::null(),
            signal_semaphore: self.sleep_semaphore,
            value: self.sleep_value,
        };
        unsafe {
            if (fns.sleep)(device.handle(), swapchain, &info) == vk::Result::SUCCESS {
                let sems = [self.sleep_semaphore];
                let vals = [self.sleep_value];
                let wait = vk::SemaphoreWaitInfo::default()
                    .semaphores(&sems)
                    .values(&vals);
                if device.wait_semaphores(&wait, Duration::from_millis(1).as_nanos() as u64)
                    == Err(vk::Result::TIMEOUT)
                    && !self.warned_sleep_timeout
                {
                    self.warned_sleep_timeout = true;
                    warn!("VK_NV_low_latency2 sleep wait timed out on VK_KHR_display swapchain");
                }
            }
        }
    }

    pub fn set_marker(
        &self,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
        marker: LatencyMarker,
    ) {
        if self.mode == ReflexMode::Off {
            return;
        }
        let Some(ref fns) = self.fns else { return };
        let info = VkSetLatencyMarkerInfoNV {
            s_type: S_TYPE_SET_LATENCY_MARKER_INFO_NV,
            p_next: ptr::null(),
            present_id: self.present_id,
            marker: marker as u32,
        };
        unsafe {
            (fns.set_marker)(device.handle(), swapchain, &info);
        }
    }

    pub fn poll_timings(
        &mut self,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
    ) -> LatencyStats {
        let now = Instant::now();
        if self
            .last_frame_start
            .is_some_and(|l| now.duration_since(l) >= IDLE_ZERO_THRESHOLD)
        {
            self.frame_timestamps.clear();
            self.stats.fps = 0.0;
            self.stats.frame_ms = 0.0;
            self.stats.gpu_ms = 0.0;
            self.stats.total_latency_ms = 0.0;
            return self.stats;
        }
        self.prune_window(now);
        self.recompute_fps(now);

        if let Some(ref fns) = self.fns
            && self.mode != ReflexMode::Off
        {
            let mut reports = [VkLatencyTimingsFrameReportNV {
                s_type: S_TYPE_LATENCY_TIMINGS_FRAME_REPORT_NV,
                ..Default::default()
            }; 8];
            let mut info = VkGetLatencyMarkerInfoNV {
                s_type: S_TYPE_GET_LATENCY_MARKER_INFO_NV,
                p_next: ptr::null(),
                timing_count: reports.len() as u32,
                p_timings: reports.as_mut_ptr(),
            };
            unsafe {
                (fns.get_timings)(device.handle(), swapchain, &mut info);
            }
            if info.timing_count > 0 {
                let last = reports[(info.timing_count as usize - 1).min(reports.len() - 1)];
                if last.gpu_render_end_time_us > last.gpu_render_start_time_us {
                    let ms = (last.gpu_render_end_time_us - last.gpu_render_start_time_us) as f32
                        / 1000.0;
                    if ms < 500.0 {
                        self.stats.gpu_ms = ms;
                    }
                }
                if last.present_end_time_us > last.sim_start_time_us {
                    let ms = (last.present_end_time_us - last.sim_start_time_us) as f32 / 1000.0;
                    if ms < 500.0 {
                        self.stats.total_latency_ms = ms;
                    }
                }
            }
        }
        self.stats
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        if self.sleep_semaphore != vk::Semaphore::null() {
            unsafe { device.destroy_semaphore(self.sleep_semaphore, None) };
            self.sleep_semaphore = vk::Semaphore::null();
        }
    }
}
