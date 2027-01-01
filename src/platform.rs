use rustix::buffer;
use rustix::event::{self, epoll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::time::{self, Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec};
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::ptr::NonNull;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Token(pub u64);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Interest(u32);
impl Interest {
    pub const READABLE: Self = Self(1 << 0);
    pub const WRITABLE: Self = Self(1 << 1);
    pub const EDGE_TRIGGERED: Self = Self(1 << 2);
    pub const fn or(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
    pub const fn has(self, rhs: Self) -> bool {
        (self.0 & rhs.0) != 0
    }
    fn to_epoll(self) -> epoll::EventFlags {
        let mut f = epoll::EventFlags::RDHUP;
        f.set(
            epoll::EventFlags::IN | epoll::EventFlags::PRI,
            self.has(Self::READABLE),
        );
        f.set(epoll::EventFlags::OUT, self.has(Self::WRITABLE));
        f.set(epoll::EventFlags::ET, self.has(Self::EDGE_TRIGGERED));
        f
    }
}

#[derive(Clone, Copy)]
pub struct Event {
    event: epoll::Event,
}
impl Event {
    #[inline]
    fn flags(&self) -> epoll::EventFlags {
        self.event.flags
    }
    #[inline]
    pub fn token(&self) -> Token {
        Token(self.event.data.u64())
    }
    #[inline]
    pub fn is_readable(&self) -> bool {
        self.flags()
            .intersects(epoll::EventFlags::IN | epoll::EventFlags::PRI)
    }
    #[inline]
    pub fn is_writable(&self) -> bool {
        self.flags().contains(epoll::EventFlags::OUT)
    }
    #[inline]
    pub fn is_hangup(&self) -> bool {
        self.flags()
            .intersects(epoll::EventFlags::HUP | epoll::EventFlags::RDHUP)
    }
    #[inline]
    pub fn is_error(&self) -> bool {
        self.flags().contains(epoll::EventFlags::ERR)
    }
}

pub struct Events {
    storage: Vec<epoll::Event>,
}
impl Events {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            storage: Vec::with_capacity(cap),
        }
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Event> + '_ {
        self.storage.iter().copied().map(|event| Event { event })
    }
}

pub struct Poll {
    fd: OwnedFd,
}
impl Poll {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            fd: epoll::create(epoll::CreateFlags::CLOEXEC)?,
        })
    }
    pub fn register(&self, src: impl AsFd, tok: Token, int: Interest) -> io::Result<()> {
        epoll::add(self, src, epoll::EventData::new_u64(tok.0), int.to_epoll()).map_err(Into::into)
    }
    pub fn reregister(&self, src: impl AsFd, tok: Token, int: Interest) -> io::Result<()> {
        epoll::modify(self, src, epoll::EventData::new_u64(tok.0), int.to_epoll())
            .map_err(Into::into)
    }
    pub fn deregister(&self, src: impl AsFd) -> io::Result<()> {
        epoll::delete(self, src).map_err(Into::into)
    }
    pub fn poll(&self, events: &mut Events, timeout: Option<Duration>) -> io::Result<()> {
        events.storage.clear();
        let ts = timeout.map(|d| {
            d.try_into().unwrap_or(event::Timespec {
                tv_sec: event::Secs::MAX,
                tv_nsec: 999_999_999,
            })
        });
        match epoll::wait(
            self,
            buffer::spare_capacity(&mut events.storage),
            ts.as_ref(),
        ) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(e) => Err(io::Error::from(e)),
        }
    }
}
impl AsFd for Poll {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
impl AsRawFd for Poll {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

pub struct MappedMemory {
    base: NonNull<c_void>,
    map_len: usize,
    off: usize,
    len: usize,
}
impl MappedMemory {
    pub fn map_readonly(file: impl AsFd, offset: u64, data_len: usize) -> io::Result<Self> {
        if data_len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero map"));
        }
        let ps = rustix::param::page_size() as u64;
        let aligned = (offset / ps) * ps;
        let off = (offset - aligned) as usize;
        let map_len = off + data_len;
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                map_len,
                ProtFlags::READ,
                MapFlags::SHARED,
                file,
                aligned,
            )?
        };
        Ok(Self {
            base: NonNull::new(ptr).ok_or_else(|| io::Error::other("null mmap"))?,
            map_len,
            off,
            len: data_len,
        })
    }
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(self.base.as_ptr().cast::<u8>().add(self.off), self.len)
        }
    }
}
impl Drop for MappedMemory {
    fn drop(&mut self) {
        let _ = unsafe { munmap(self.base.as_ptr(), self.map_len) };
    }
}

pub struct TimerFd {
    fd: OwnedFd,
}
impl TimerFd {
    pub fn new_monotonic() -> io::Result<Self> {
        Ok(Self {
            fd: time::timerfd_create(
                TimerfdClockId::Monotonic,
                TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
            )?,
        })
    }
    pub fn set_interval(&self, interval: Duration) -> io::Result<()> {
        let ts = time::Timespec::try_from(interval)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "overflow"))?;
        time::timerfd_settime(
            &self.fd,
            TimerfdTimerFlags::empty(),
            &Itimerspec {
                it_interval: ts,
                it_value: ts,
            },
        )?;
        Ok(())
    }
    pub fn set_oneshot(&self, delay: Duration) -> io::Result<()> {
        let ts = time::Timespec::try_from(delay)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "overflow"))?;
        let z = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        time::timerfd_settime(
            &self.fd,
            TimerfdTimerFlags::empty(),
            &Itimerspec {
                it_interval: z,
                it_value: ts,
            },
        )?;
        Ok(())
    }
    pub fn disarm(&self) -> io::Result<()> {
        let z = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        time::timerfd_settime(
            &self.fd,
            TimerfdTimerFlags::empty(),
            &Itimerspec {
                it_interval: z,
                it_value: z,
            },
        )?;
        Ok(())
    }
    pub fn drain(&self) -> io::Result<u64> {
        let mut total = 0u64;
        let mut buf = [0u8; 8];
        loop {
            match rustix::io::read(&self.fd, &mut buf) {
                Ok(8) => total = total.saturating_add(u64::from_ne_bytes(buf)),
                Ok(_) => break,
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        Ok(total)
    }
}
impl AsFd for TimerFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
