use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{AddressFamily, Protocol, RecvFlags, SocketFlags, SocketType, bind, socket_with};
use std::io;
use std::mem::MaybeUninit;
use std::num::NonZero;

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
        let fd = socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            Some(proto),
        )?;
        let udev_grp = SocketAddrNetlink::new(0, 2);
        if bind(&fd, &udev_grp).is_err() {
            bind(&fd, &SocketAddrNetlink::new(0, 1))?;
        }
        Ok(Self { fd })
    }
    pub fn poll_events(&self) -> io::Result<Vec<HotplugAction>> {
        let mut buf = [const { MaybeUninit::<u8>::uninit() }; 4096];
        let mut actions = Vec::new();
        loop {
            match rustix::net::recv(&self.fd, &mut buf, RecvFlags::DONTWAIT) {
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
