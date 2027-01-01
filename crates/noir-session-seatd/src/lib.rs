//! Seat management (`seatd` Unix socket client) and netlink input hotplug monitoring.

use noir_macros::WireStruct;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{
    self, AddressFamily, Protocol, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags,
    SendAncillaryBuffer, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
};
use std::collections::VecDeque;
use std::ffi::CStr;
use std::io::{self, Error, ErrorKind, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::num::NonZero;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

mod op {
    pub const SERVER_FLAG: u16 = 0x8000;
    pub const SERVER_ERROR: u16 = 0x8000;
    pub const OPEN_SEAT: u16 = 1;
    pub const CLOSE_SEAT: u16 = 2;
    pub const OPEN_DEV: u16 = 3;
    pub const CLOSE_DEV: u16 = 4;
    pub const DISABLE_SEAT: u16 = 6;
    pub const EVT_ENABLE: u16 = 0x8006;
    pub const EVT_DISABLE: u16 = 0x8007;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeatEvent {
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, Debug, WireStruct)]
struct SeatPacketHeader {
    opcode: u16,
    length: u16,
}

pub struct SeatClient {
    fd: OwnedFd,
    buf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    pub active: bool,
}

impl SeatClient {
    pub fn connect() -> io::Result<Self> {
        let path = std::env::var("SEATD_SOCK").unwrap_or_else(|_| String::from("/run/seatd.sock"));
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let addr = SocketAddrUnix::new(path.as_str())?;
        net::connect(&fd, &addr)?;
        Ok(Self {
            fd,
            buf: Vec::with_capacity(1024),
            fds: VecDeque::new(),
            active: false,
        })
    }

    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        rustix::io::ioctl_fionbio(&self.fd, nb)?;
        Ok(())
    }

    fn recv_with_fds(&mut self, nb: bool) -> io::Result<bool> {
        let flags = if nb {
            RecvFlags::DONTWAIT
        } else {
            RecvFlags::empty()
        };
        let mut stack = [0u8; 4096];
        loop {
            let mut iov = [IoSliceMut::new(&mut stack)];
            let mut cmsg = [const { MaybeUninit::uninit() }; rustix::cmsg_space!(ScmRights(16))];
            let mut anc = RecvAncillaryBuffer::new(&mut cmsg);
            match net::recvmsg(&self.fd, &mut iov, &mut anc, flags) {
                Ok(m) => {
                    if m.bytes == 0 {
                        return Ok(false);
                    }
                    self.buf.extend_from_slice(&stack[..m.bytes]);
                    for it in anc.drain() {
                        if let RecvAncillaryMessage::ScmRights(d) = it {
                            self.fds.extend(d);
                        }
                    }
                    if !nb {
                        return Ok(true);
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => return Ok(true),
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::CONNRESET) => return Ok(false),
                Err(e) => return Err(io::Error::from(e)),
            }
        }
    }

    fn send(&self, opcode: u16, payload: &[u8]) -> io::Result<()> {
        let hdr = SeatPacketHeader {
            opcode,
            length: payload.len() as u16,
        };
        let mut pkt = Vec::with_capacity(SeatPacketHeader::WIRE_SIZE + payload.len());
        pkt.extend_from_slice(&hdr.to_wire_bytes());
        pkt.extend_from_slice(payload);
        let mut rem = pkt.as_slice();
        while !rem.is_empty() {
            let iov = [IoSlice::new(rem)];
            let mut empty = SendAncillaryBuffer::default();
            match net::sendmsg(&self.fd, &iov, &mut empty, SendFlags::NOSIGNAL) {
                Ok(n) => rem = &rem[n..],
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        Ok(())
    }

    fn pop(&mut self) -> Option<(SeatPacketHeader, Vec<u8>)> {
        let hdr = SeatPacketHeader::from_wire_bytes(&self.buf)?;
        let total = SeatPacketHeader::WIRE_SIZE + usize::from(hdr.length);
        if self.buf.len() < total {
            return None;
        }
        let payload = self.buf[SeatPacketHeader::WIRE_SIZE..total].to_vec();
        self.buf.drain(0..total);
        Some((hdr, payload))
    }

    fn wait_reply(&mut self) -> io::Result<(SeatPacketHeader, Vec<u8>)> {
        loop {
            while let Some((hdr, payload)) = self.pop() {
                if hdr.opcode == op::SERVER_ERROR {
                    let code = i32::from_ne_bytes(payload[..4].try_into().unwrap_or([0; 4]));
                    return Err(Error::from_raw_os_error(code));
                }
                if hdr.opcode == op::EVT_ENABLE {
                    self.active = true;
                    continue;
                }
                return Ok((hdr, payload));
            }
            if !self.recv_with_fds(false)? {
                return Err(Error::new(ErrorKind::UnexpectedEof, "seatd closed"));
            }
        }
    }

    pub fn dispatch(&mut self) -> io::Result<Vec<SeatEvent>> {
        if !self.recv_with_fds(true)? {
            return Err(Error::new(ErrorKind::UnexpectedEof, "seatd closed"));
        }
        let mut evs = Vec::new();
        while let Some((hdr, _)) = self.pop() {
            match hdr.opcode {
                op::EVT_ENABLE => {
                    self.active = true;
                    evs.push(SeatEvent::Enabled);
                }
                op::EVT_DISABLE => {
                    self.active = false;
                    self.send(op::DISABLE_SEAT, &[])?;
                    evs.push(SeatEvent::Disabled);
                }
                _ => {}
            }
        }
        Ok(evs)
    }

    pub fn open_seat(&mut self) -> io::Result<String> {
        self.send(op::OPEN_SEAT, &[])?;
        let (hdr, payload) = self.wait_reply()?;
        if hdr.opcode != (op::SERVER_FLAG | op::OPEN_SEAT) {
            return Err(Error::new(ErrorKind::InvalidData, "bad open_seat reply"));
        }
        Ok(CStr::from_bytes_until_nul(&payload[2..])
            .map_err(|e| Error::new(ErrorKind::InvalidData, e))?
            .to_string_lossy()
            .into_owned())
    }

    pub fn open_device(&mut self, path: impl AsRef<Path>) -> io::Result<(i32, OwnedFd)> {
        let bytes = path.as_ref().as_os_str().as_bytes();
        let len = u16::try_from(bytes.len() + 1)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "path too long"))?;
        let mut payload = Vec::with_capacity(2 + bytes.len() + 1);
        payload.extend_from_slice(&len.to_ne_bytes());
        payload.extend_from_slice(bytes);
        payload.push(0);
        self.send(op::OPEN_DEV, &payload)?;
        let (hdr, payload) = self.wait_reply()?;
        if hdr.opcode != (op::SERVER_FLAG | op::OPEN_DEV) {
            return Err(Error::new(ErrorKind::InvalidData, "bad open_device reply"));
        }
        let id = i32::from_ne_bytes(payload[..4].try_into().unwrap_or([0; 4]));
        let fd = self
            .fds
            .pop_front()
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "missing device fd"))?;
        Ok((id, fd))
    }

    pub fn close_device(&mut self, id: i32) -> io::Result<()> {
        self.send(op::CLOSE_DEV, &id.to_ne_bytes())?;
        let _ = self.wait_reply()?;
        Ok(())
    }

    pub fn close_seat(&mut self) -> io::Result<()> {
        self.send(op::CLOSE_SEAT, &[])?;
        let _ = self.wait_reply()?;
        Ok(())
    }
}

impl AsFd for SeatClient {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HotplugAction {
    Add(String),
    Remove(String),
}

pub struct UeventMonitor {
    fd: OwnedFd,
}

impl UeventMonitor {
    pub fn new() -> io::Result<Self> {
        let proto = Protocol::from_raw(NonZero::new(15).unwrap());
        let fd = net::socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            Some(proto),
        )?;
        let udev_grp = SocketAddrNetlink::new(0, 2);
        if net::bind(&fd, &udev_grp).is_err() {
            net::bind(&fd, &SocketAddrNetlink::new(0, 1))?;
        }
        Ok(Self { fd })
    }

    pub fn poll_events(&self) -> io::Result<Vec<HotplugAction>> {
        let mut buf = [const { MaybeUninit::<u8>::uninit() }; 4096];
        let mut actions = Vec::new();
        loop {
            match net::recv(&self.fd, &mut buf, RecvFlags::DONTWAIT) {
                Ok(((slice, _), _)) => {
                    if let Some(a) = parse_uevent(slice) {
                        actions.push(a);
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        Ok(actions)
    }
}

fn parse_uevent(bytes: &[u8]) -> Option<HotplugAction> {
    let (mut action, mut dev, mut is_input) = (None, None, false);
    for field in bytes.split(|&b| b == 0) {
        let Ok(t) = std::str::from_utf8(field) else {
            continue;
        };
        if let Some(v) = t.strip_prefix("ACTION=") {
            action = Some(v);
        } else if let Some(v) = t.strip_prefix("DEVNAME=") {
            dev = Some(v);
        } else if t == "SUBSYSTEM=input" {
            is_input = true;
        }
    }
    if !is_input {
        return None;
    }
    let rel = dev?;
    if !rel.starts_with("input/event") {
        return None;
    }
    let path = format!("/dev/{rel}");
    match action? {
        "add" => Some(HotplugAction::Add(path)),
        "remove" => Some(HotplugAction::Remove(path)),
        _ => None,
    }
}

impl AsFd for UeventMonitor {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
