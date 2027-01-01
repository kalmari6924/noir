use crate::platform::UnixSocket;
use noir_macros::WireStruct;
use std::collections::VecDeque;
use std::ffi::CStr;
use std::io::{self, Error, ErrorKind};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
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
    sock: UnixSocket,
    buf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    pub active: bool,
}

impl SeatClient {
    pub fn connect() -> io::Result<Self> {
        let path = std::env::var("SEATD_SOCK").unwrap_or_else(|_| String::from("/run/seatd.sock"));
        Ok(Self {
            sock: UnixSocket::connect(path)?,
            buf: Vec::with_capacity(1024),
            fds: VecDeque::new(),
            active: false,
        })
    }
    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        self.sock.set_nonblocking(nb)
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
            let n = self.sock.send_with_fds(rem, &[], false)?;
            rem = &rem[n..];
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
            if !self
                .sock
                .recv_with_fds(&mut self.buf, &mut self.fds, false)?
            {
                return Err(Error::new(ErrorKind::UnexpectedEof, "seatd closed"));
            }
        }
    }

    pub fn dispatch(&mut self) -> io::Result<Vec<SeatEvent>> {
        if !self
            .sock
            .recv_with_fds(&mut self.buf, &mut self.fds, true)?
        {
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
        self.sock.as_fd()
    }
}
