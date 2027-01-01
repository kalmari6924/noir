//! NVIDIA Reflex (`VK_NV_low_latency2`) raw Vulkan 1.4 interop + accurate FPS/latency counter.

use ash::vk;
use noir_core::config::ReflexMode;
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

pub struct ReflexController {
    fns: Option<ReflexFns>,
    sleep_semaphore: vk::Semaphore,
    sleep_value: u64,
    present_id: u64,
    mode: ReflexMode,
    fps_window_start: Instant,
    fps_window_frames: u32,
    last_frame_start: Instant,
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
            unsafe {
                let load =
                    |name: &CStr| instance.get_device_proc_addr(device.handle(), name.as_ptr());
                match (
                    load(c"vkSetLatencySleepModeNV"),
                    load(c"vkLatencySleepNV"),
                    load(c"vkSetLatencyMarkerNV"),
                    load(c"vkGetLatencyTimingsNV"),
                ) {
                    (Some(a), Some(b), Some(c), Some(d)) => {
                        info!("Loaded VK_NV_low_latency2 (NVIDIA Reflex) entry points");
                        Some(ReflexFns {
                            set_sleep_mode: std::mem::transmute::<
                                unsafe extern "system" fn(),
                                PfnSetLatencySleepModeNV,
                            >(a),
                            sleep: std::mem::transmute::<
                                unsafe extern "system" fn(),
                                PfnLatencySleepNV,
                            >(b),
                            set_marker: std::mem::transmute::<
                                unsafe extern "system" fn(),
                                PfnSetLatencyMarkerNV,
                            >(c),
                            get_timings: std::mem::transmute::<
                                unsafe extern "system" fn(),
                                PfnGetLatencyTimingsNV,
                            >(d),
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

        let now = Instant::now();
        let reflex_active = fns.is_some() && sleep_semaphore != vk::Semaphore::null();
        Self {
            fns,
            sleep_semaphore,
            sleep_value: 0,
            present_id: 1,
            mode,
            fps_window_start: now,
            fps_window_frames: 0,
            last_frame_start: now,
            stats: LatencyStats {
                reflex_active,
                ..Default::default()
            },
        }
    }

    pub fn next_frame(&mut self) -> u64 {
        let now = Instant::now();
        let dt_ms = now.duration_since(self.last_frame_start).as_secs_f32() * 1000.0;
        self.last_frame_start = now;
        // True wall-clock frame counter over 0.5s window (never inflated by micro-bursts).
        self.fps_window_frames += 1;
        let elapsed = now.duration_since(self.fps_window_start).as_secs_f32();
        if elapsed >= 0.5 {
            self.stats.fps = self.fps_window_frames as f32 / elapsed;
            self.fps_window_frames = 0;
            self.fps_window_start = now;
        }
        if dt_ms < 250.0 {
            self.stats.frame_ms = self.stats.frame_ms * 0.85 + dt_ms * 0.15;
        }
        self.present_id = self.present_id.wrapping_add(1).max(1);
        self.present_id
    }

    pub fn apply_mode(
        &mut self,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
        mode: ReflexMode,
    ) {
        self.mode = mode;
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
                let _ = device.wait_semaphores(&wait, Duration::from_millis(8).as_nanos() as u64);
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
                    self.stats.gpu_ms =
                        (last.gpu_render_end_time_us - last.gpu_render_start_time_us) as f32
                            / 1000.0;
                }
                if last.present_end_time_us > last.sim_start_time_us {
                    self.stats.total_latency_ms =
                        (last.present_end_time_us - last.sim_start_time_us) as f32 / 1000.0;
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
