use rustix::event::{EventfdFlags, eventfd};
use rustix::fd::{AsFd, AsRawFd, OwnedFd};
use rustix::fs::{self, Mode, OFlags};
use rustix::io;
use rustix::ioctl::{self, opcode};
use std::sync::Arc;

#[repr(C)]
#[derive(Default)]
struct DrmSyncobjHandle {
    handle: u32,
    flags: u32,
    fd: i32,
    padding: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmSyncobjDestroy {
    handle: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmSyncobjEventfd {
    handle: u32,
    flags: u32,
    point: u64,
    fd: i32,
    padding: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmSyncobjTimelineArray {
    handles_ptr: u64,
    points_ptr: u64,
    count: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmSyncobjTimelineWait {
    handles_ptr: u64,
    points_ptr: u64,
    timeout_ns: i64,
    count: u32,
    flags: u32,
    first_signaled: u32,
    padding: u32,
}

pub struct DrmRenderDevice {
    fd: OwnedFd,
}

impl DrmRenderDevice {
    pub fn open() -> io::Result<Arc<Self>> {
        let fd = fs::open(
            "/dev/dri/renderD128",
            OFlags::RDWR | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .or_else(|_| {
            fs::open(
                "/dev/dri/card0",
                OFlags::RDWR | OFlags::CLOEXEC,
                Mode::empty(),
            )
        })?;
        Ok(Arc::new(Self { fd }))
    }

    pub fn import_timeline_fd(&self, sync_fd: impl AsFd) -> io::Result<u32> {
        let mut arg = DrmSyncobjHandle {
            fd: sync_fd.as_fd().as_raw_fd(),
            ..Default::default()
        };
        unsafe {
            ioctl::ioctl(
                &self.fd,
                ioctl::Updater::<{ opcode::read_write::<DrmSyncobjHandle>(b'd', 0xC2) }, _>::new(
                    &mut arg,
                ),
            )?;
        }
        Ok(arg.handle)
    }

    pub fn destroy_handle(&self, handle: u32) {
        let mut arg = DrmSyncobjDestroy { handle, padding: 0 };
        let _ = unsafe {
            ioctl::ioctl(
                &self.fd,
                ioctl::Updater::<{ opcode::read_write::<DrmSyncobjDestroy>(b'd', 0xC0) }, _>::new(
                    &mut arg,
                ),
            )
        };
    }

    pub fn is_point_signaled(&self, handle: u32, point: u64) -> bool {
        let mut handles = [handle];
        let mut points = [point];
        let mut arg = DrmSyncobjTimelineWait {
            handles_ptr: handles.as_mut_ptr() as u64,
            points_ptr: points.as_mut_ptr() as u64,
            timeout_ns: 0,
            count: 1,
            flags: 1, // WAIT_ALL
            first_signaled: 0,
            padding: 0,
        };
        unsafe {
            ioctl::ioctl(
                &self.fd,
                ioctl::Updater::<
                    { opcode::read_write::<DrmSyncobjTimelineWait>(b'd', 0xCA) },
                    _,
                >::new(&mut arg),
            )
            .is_ok()
        }
    }

    pub fn register_point_eventfd(&self, handle: u32, point: u64) -> io::Result<OwnedFd> {
        let efd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        let mut arg = DrmSyncobjEventfd {
            handle,
            flags: 0,
            point,
            fd: efd.as_raw_fd(),
            padding: 0,
        };
        unsafe {
            ioctl::ioctl(
                &self.fd,
                ioctl::Updater::<{ opcode::read_write::<DrmSyncobjEventfd>(b'd', 0xCF) }, _>::new(
                    &mut arg,
                ),
            )?;
        }
        Ok(efd)
    }

    pub fn signal_point(&self, handle: u32, point: u64) -> io::Result<()> {
        let mut handles = [handle];
        let mut points = [point];
        let mut arg = DrmSyncobjTimelineArray {
            handles_ptr: handles.as_mut_ptr() as u64,
            points_ptr: points.as_mut_ptr() as u64,
            count: 1,
            flags: 0,
        };
        unsafe {
            ioctl::ioctl(
                &self.fd,
                ioctl::Updater::<
                    { opcode::read_write::<DrmSyncobjTimelineArray>(b'd', 0xCD) },
                    _,
                >::new(&mut arg),
            )
        }
    }
}

pub struct SyncobjTimeline {
    dev: Arc<DrmRenderDevice>,
    handle: u32,
}

impl SyncobjTimeline {
    pub fn from_fd(dev: Arc<DrmRenderDevice>, fd: impl AsFd) -> io::Result<Arc<Self>> {
        let handle = dev.import_timeline_fd(fd)?;
        Ok(Arc::new(Self { dev, handle }))
    }
}

impl Drop for SyncobjTimeline {
    fn drop(&mut self) {
        self.dev.destroy_handle(self.handle);
    }
}

#[derive(Clone)]
pub struct SyncobjPoint {
    pub timeline: Arc<SyncobjTimeline>,
    pub point: u64,
}

impl SyncobjPoint {
    #[inline]
    pub fn is_signaled(&self) -> bool {
        self.timeline
            .dev
            .is_point_signaled(self.timeline.handle, self.point)
    }
    #[inline]
    pub fn register_eventfd(&self) -> io::Result<OwnedFd> {
        self.timeline
            .dev
            .register_point_eventfd(self.timeline.handle, self.point)
    }
    #[inline]
    pub fn signal(&self) {
        let _ = self
            .timeline
            .dev
            .signal_point(self.timeline.handle, self.point);
    }
}
