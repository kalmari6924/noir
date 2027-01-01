//! Low-level Wayland wire framing, zero-copy `PacketHeader` via `#[derive(WireStruct)]`,
//! and non-blocking SCM_RIGHTS socket transport.

use noir_macros::WireStruct;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    EndOfBuffer,
    InvalidUtf8,
    MissingFd,
    UnknownObject(u32),
    UnknownOpcode(u16),
}

#[derive(Clone, Copy, Debug, WireStruct)]
pub struct RawWireHeader {
    pub object_id: u32,
    pub opcode_and_size: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct PacketHeader {
    pub object_id: u32,
    pub opcode: u16,
    pub size: usize,
}

impl PacketHeader {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let raw = RawWireHeader::from_wire_bytes(bytes)?;
        let opcode = (raw.opcode_and_size & 0xFFFF) as u16;
        let size = usize::from((raw.opcode_and_size >> 16) as u16);
        (size >= RawWireHeader::WIRE_SIZE && bytes.len() >= size).then_some(Self {
            object_id: raw.object_id,
            opcode,
            size,
        })
    }
}

pub struct WireReader<'a> {
    data: &'a [u8],
    fds: &'a mut VecDeque<OwnedFd>,
}

impl<'a> WireReader<'a> {
    pub fn new(payload: &'a [u8], fds: &'a mut VecDeque<OwnedFd>) -> Self {
        Self { data: payload, fds }
    }

    pub fn read_u32(&mut self) -> Result<u32, WireError> {
        let (b, rest) = self
            .data
            .split_first_chunk::<4>()
            .ok_or(WireError::EndOfBuffer)?;
        self.data = rest;
        Ok(u32::from_ne_bytes(*b))
    }

    pub fn read_i32(&mut self) -> Result<i32, WireError> {
        self.read_u32().map(|v| v as i32)
    }

    pub fn read_string(&mut self) -> Result<String, WireError> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| WireError::EndOfBuffer)?;
        if len == 0 {
            return Ok(String::new());
        }
        let aligned = (len + 3) & !3;
        let (slice, rest) = self
            .data
            .split_at_checked(aligned)
            .ok_or(WireError::EndOfBuffer)?;
        self.data = rest;
        let text = slice
            .get(..len)
            .ok_or(WireError::EndOfBuffer)?
            .trim_suffix(&[0]);
        String::from_utf8(text.to_vec()).map_err(|_| WireError::InvalidUtf8)
    }

    pub fn read_optional_string(&mut self) -> Result<Option<String>, WireError> {
        let s = self.read_string()?;
        Ok((!s.is_empty()).then_some(s))
    }

    pub fn read_array(&mut self) -> Result<&'a [u8], WireError> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| WireError::EndOfBuffer)?;
        let aligned = (len + 3) & !3;
        let (slice, rest) = self
            .data
            .split_at_checked(aligned)
            .ok_or(WireError::EndOfBuffer)?;
        self.data = rest;
        slice.get(..len).ok_or(WireError::EndOfBuffer)
    }

    pub fn take_fd(&mut self) -> Result<OwnedFd, WireError> {
        self.fds.pop_front().ok_or(WireError::MissingFd)
    }
}

pub struct WireBuilder {
    buf: Vec<u8>,
}

impl WireBuilder {
    pub fn new(object_id: u32, opcode: u16) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(
            &RawWireHeader {
                object_id,
                opcode_and_size: u32::from(opcode),
            }
            .to_wire_bytes(),
        );
        Self { buf }
    }

    pub fn put_u32(&mut self, value: u32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_ne_bytes());
        self
    }

    pub fn put_i32(&mut self, value: i32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_ne_bytes());
        self
    }

    pub fn put_string(&mut self, text: &str) -> &mut Self {
        let bytes = text.as_bytes();
        self.put_u32((bytes.len() + 1) as u32);
        self.buf.extend_from_slice(bytes);
        self.buf.push(0);
        self.pad4();
        self
    }

    pub fn put_array(&mut self, bytes: &[u8]) -> &mut Self {
        self.put_u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
        self.pad4();
        self
    }

    fn pad4(&mut self) {
        let rem = self.buf.len() % 4;
        if rem != 0 {
            self.buf.extend_from_slice(&[0u8; 3][..4 - rem]);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        let size = self.buf.len() as u32;
        if let Some(hdr) = self.buf.get_mut(..RawWireHeader::WIRE_SIZE) {
            let opcode = u16::from_ne_bytes([hdr[4], hdr[5]]);
            hdr[4..8].copy_from_slice(&(u32::from(opcode) | (size << 16)).to_ne_bytes());
        }
        self.buf
    }
}

struct OutgoingChunk {
    bytes: Vec<u8>,
    fds: Vec<OwnedFd>,
}

pub struct ClientConnection {
    fd: OwnedFd,
    incoming_bytes: Vec<u8>,
    incoming_fds: VecDeque<OwnedFd>,
    outgoing: VecDeque<OutgoingChunk>,
}

impl ClientConnection {
    pub fn new(fd: OwnedFd) -> Self {
        Self {
            fd,
            incoming_bytes: Vec::with_capacity(8192),
            incoming_fds: VecDeque::new(),
            outgoing: VecDeque::new(),
        }
    }

    pub fn read_incoming(&mut self) -> io::Result<bool> {
        let mut stack = [0u8; 4096];
        loop {
            let mut iov = [IoSliceMut::new(&mut stack)];
            let mut cmsg = [const { MaybeUninit::uninit() }; rustix::cmsg_space!(ScmRights(16))];
            let mut anc = RecvAncillaryBuffer::new(&mut cmsg);
            match rustix::net::recvmsg(&self.fd, &mut iov, &mut anc, RecvFlags::DONTWAIT) {
                Ok(msg) => {
                    if msg.bytes == 0 {
                        return Ok(false);
                    }
                    self.incoming_bytes.extend_from_slice(&stack[..msg.bytes]);
                    for item in anc.drain() {
                        if let RecvAncillaryMessage::ScmRights(fds) = item {
                            self.incoming_fds.extend(fds);
                        }
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => return Ok(true),
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
    }

    #[inline]
    pub fn incoming_bytes(&mut self) -> &mut Vec<u8> {
        &mut self.incoming_bytes
    }

    #[inline]
    pub fn incoming_fds(&mut self) -> &mut VecDeque<OwnedFd> {
        &mut self.incoming_fds
    }

    pub fn queue_packet(&mut self, bytes: Vec<u8>) {
        if let Some(last) = self.outgoing.back_mut()
            && last.fds.is_empty()
            && last.bytes.len() + bytes.len() <= 8192
        {
            last.bytes.extend_from_slice(&bytes);
            return;
        }
        self.outgoing.push_back(OutgoingChunk {
            bytes,
            fds: Vec::new(),
        });
    }

    pub fn queue_packet_with_fd(&mut self, bytes: Vec<u8>, fd: BorrowedFd<'_>) {
        if let Ok(cloned) = fd.try_clone_to_owned() {
            self.outgoing.push_back(OutgoingChunk {
                bytes,
                fds: vec![cloned],
            });
        }
    }

    #[inline]
    pub fn has_pending_outgoing(&self) -> bool {
        !self.outgoing.is_empty()
    }

    pub fn flush(&mut self) -> io::Result<()> {
        let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
        while let Some(front) = self.outgoing.front_mut() {
            let borrowed: Vec<BorrowedFd<'_>> = front.fds.iter().map(AsFd::as_fd).collect();
            let iov = [IoSlice::new(&front.bytes)];
            let res = if borrowed.is_empty() {
                let mut empty = SendAncillaryBuffer::default();
                rustix::net::sendmsg(&self.fd, &iov, &mut empty, flags)
            } else {
                let mut cmsg =
                    [const { MaybeUninit::uninit() }; rustix::cmsg_space!(ScmRights(16))];
                let mut anc = SendAncillaryBuffer::new(&mut cmsg);
                anc.push(SendAncillaryMessage::ScmRights(&borrowed));
                rustix::net::sendmsg(&self.fd, &iov, &mut anc, flags)
            };
            match res {
                Ok(0) => break,
                Ok(sent) => {
                    front.fds.clear();
                    if sent >= front.bytes.len() {
                        self.outgoing.pop_front();
                    } else {
                        front.bytes.drain(0..sent);
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        Ok(())
    }
}

impl AsFd for ClientConnection {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
