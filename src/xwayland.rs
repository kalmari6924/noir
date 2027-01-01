use crate::platform::{Interest, Poll, Token};
use noir_core::fsm::{XwaylandEffect, XwaylandEvent, XwaylandMachine};
use rustix::fd::{AsRawFd, BorrowedFd, OwnedFd};
use rustix::fs::{self, Mode, OFlags};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use rustix::process::{PidfdFlags, pidfd_open};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use tracing::{error, info, warn};

pub struct XwaylandManager {
    display_num: u32,
    unix_fd: OwnedFd,
    abs_fd: OwnedFd,
    sock_path: PathBuf,
    lock_path: PathBuf,
    bin: String,
    child: Option<(Child, OwnedFd)>,
    unix_tok: Token,
    abs_tok: Token,
    exit_tok: Token,
    abs_bound: bool,
    machine: XwaylandMachine,
}

impl XwaylandManager {
    pub fn bind(
        bin: String,
        unix_tok: Token,
        abs_tok: Token,
        exit_tok: Token,
        poll: &Poll,
    ) -> io::Result<Self> {
        let _ = fs::mkdir("/tmp/.X11-unix", Mode::from_bits_truncate(0o1777));
        for n in 0..32u32 {
            let lock_path = PathBuf::from(format!("/tmp/.X{n}-lock"));
            let sock_path = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
            let Ok(lf) = fs::open(
                &lock_path,
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
            ) else {
                continue;
            };
            let _ = rustix::io::write(&lf, format!("{:10}\n", std::process::id()).as_bytes());
            drop(lf);
            let _ = fs::unlink(&sock_path);
            let unix_fd = net::socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
                None,
            )?;
            let addr = SocketAddrUnix::new(&sock_path)?;
            if net::bind(&unix_fd, &addr).is_err() || net::listen(&unix_fd, 128).is_err() {
                let _ = fs::unlink(&lock_path);
                continue;
            }
            let abs_fd = net::socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
                None,
            )?;
            let abs_bound =
                SocketAddrUnix::new_abstract_name(format!("/tmp/.X11-unix/X{n}").as_bytes())
                    .ok()
                    .is_some_and(|a| {
                        net::bind(&abs_fd, &a).is_ok() && net::listen(&abs_fd, 128).is_ok()
                    });
            poll.register(&unix_fd, unix_tok, Interest::READABLE)?;
            if abs_bound {
                poll.register(&abs_fd, abs_tok, Interest::READABLE)?;
            }
            unsafe {
                std::env::set_var("DISPLAY", format!(":{n}"));
            }
            info!(display = format!(":{n}"), "X11 sockets armed");
            let mut machine = XwaylandMachine::new();
            let _ = machine.transition(XwaylandEvent::ListenersBound);
            return Ok(Self {
                display_num: n,
                unix_fd,
                abs_fd,
                sock_path,
                lock_path,
                bin,
                child: None,
                unix_tok,
                abs_tok,
                exit_tok,
                abs_bound,
                machine,
            });
        }
        Err(io::Error::new(io::ErrorKind::AddrInUse, "no X11 slot"))
    }

    #[inline]
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|(c, _)| c.id())
    }

    pub fn spawn_now(&mut self, poll: &Poll) {
        self.on_listener_readable(poll);
    }

    pub fn on_listener_readable(&mut self, poll: &Poll) {
        let Ok(effects) = self.machine.transition(XwaylandEvent::ClientConnected) else {
            return;
        };
        for &ef in effects {
            match ef {
                XwaylandEffect::DisarmListeners => {
                    let _ = poll.deregister(&self.unix_fd);
                    if self.abs_bound {
                        let _ = poll.deregister(&self.abs_fd);
                    }
                }
                XwaylandEffect::SpawnSatellite => {
                    if !self.spawn(poll) {
                        if let Ok(rec) = self.machine.transition(XwaylandEvent::SpawnFailed) {
                            for &r in rec {
                                if r == XwaylandEffect::RearmListeners {
                                    self.rearm(poll);
                                }
                            }
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn on_exit_readable(&mut self, poll: &Poll) {
        let Ok(effects) = self.machine.transition(XwaylandEvent::ChildExited) else {
            return;
        };
        for &ef in effects {
            match ef {
                XwaylandEffect::WaitChild => {
                    if let Some((mut c, pfd)) = self.child.take() {
                        let _ = poll.deregister(&pfd);
                        warn!(status = ?c.wait(), "xwayland-satellite exited");
                    }
                }
                XwaylandEffect::RearmListeners => self.rearm(poll),
                _ => {}
            }
        }
    }

    fn spawn(&mut self, poll: &Poll) -> bool {
        let Ok(u) = self.unix_fd.try_clone() else {
            return false;
        };
        let ur = u.as_raw_fd();
        let abs_clone = self
            .abs_bound
            .then(|| self.abs_fd.try_clone().ok())
            .flatten();
        let ar = abs_clone.as_ref().map(AsRawFd::as_raw_fd);
        let mut cmd = Command::new(&self.bin);
        cmd.arg(format!(":{}", self.display_num))
            .arg("-listenfd")
            .arg(ur.to_string());
        if let Some(ar) = ar {
            cmd.arg("-listenfd").arg(ar.to_string());
        }
        unsafe {
            cmd.pre_exec(move || {
                let _ = fcntl_setfd(BorrowedFd::borrow_raw(ur), FdFlags::empty());
                if let Some(ar) = ar {
                    let _ = fcntl_setfd(BorrowedFd::borrow_raw(ar), FdFlags::empty());
                }
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(child) => {
                info!(
                    pid = child.id(),
                    display = format!(":{host_d}", host_d = self.display_num),
                    "Spawned xwayland-satellite"
                );
                if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32)
                    && let Ok(pfd) = pidfd_open(pid, PidfdFlags::empty())
                {
                    let _ = poll.register(&pfd, self.exit_tok, Interest::READABLE);
                    self.child = Some((child, pfd));
                } else {
                    self.child = Some((child, u));
                }
                true
            }
            Err(e) => {
                error!("Failed spawning {}: {e}", self.bin);
                false
            }
        }
    }

    fn rearm(&self, poll: &Poll) {
        let _ = poll.register(&self.unix_fd, self.unix_tok, Interest::READABLE);
        if self.abs_bound {
            let _ = poll.register(&self.abs_fd, self.abs_tok, Interest::READABLE);
        }
    }
}

impl Drop for XwaylandManager {
    fn drop(&mut self) {
        if let Some((mut c, _)) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = fs::unlink(&self.sock_path);
        let _ = fs::unlink(&self.lock_path);
    }
}
