//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: The only module of capsr-host with `unsafe` code: memfd and seals, unix-socket fd passing and peer credentials, address-space reservation with tracked `MAP_FIXED` mappings, calls into the loaded image, signals and small libc helpers.
//!
//! Everything outside this file is safe Rust (`deny(unsafe_code)` at the
//! crate root). The wrappers here own their resources (RAII: `OwnedFd`,
//! [`Reservation`]), so an early return on any error path closes fds and
//! unmaps memory.
//!
//! [`Reservation`] is the heart of the loader. It reserves one `PROT_NONE`
//! range chosen by the kernel and afterwards only ever maps `MAP_FIXED`
//! *inside* that range. It also tracks, per page, the protection and the
//! backing of every mapping it made, and uses that table to refuse
//! out-of-range or wrongly-protected reads, writes and calls. That turns the
//! raw-pointer operations into safe methods whose preconditions are checked
//! here rather than trusted from the caller.
//!
//! x86-isms (SPEC S11.5): none of the syscalls is x86-specific. The one
//! architecture-dependent duty is the instruction cache: `x86_64` keeps I and D
//! caches coherent, so writing a code page (hot patch, relocation of a
//! private text page) needs no flush. An ARM64 port MUST call
//! `__builtin___clear_cache(start, end)` (or the equivalent `dc cvau` /
//! `ic ivau` sequence) in [`Reservation::protect`] when it turns a written
//! page executable; see [`flush_icache`].

#![allow(unsafe_code)]

use std::{
    collections::BTreeMap,
    ffi::{c_int, c_void, CString},
    io,
    mem::{size_of, zeroed},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::Path,
    ptr,
    time::{Duration, Instant},
};

/// `MFD_EXEC` (Linux 6.3+). Defined here so older libc crates still build.
const MFD_EXEC: libc::c_uint = 0x0010;
/// `F_SEAL_EXEC` (Linux 6.3+).
pub const F_SEAL_EXEC: u32 = 0x0020;
/// Seals the broker applies and the client requires (SPEC R4.2, R4.3).
pub const F_SEAL_SEAL: u32 = libc::F_SEAL_SEAL as u32;
pub const F_SEAL_SHRINK: u32 = libc::F_SEAL_SHRINK as u32;
pub const F_SEAL_GROW: u32 = libc::F_SEAL_GROW as u32;
pub const F_SEAL_WRITE: u32 = libc::F_SEAL_WRITE as u32;

/// Most fds a client accepts in one reply's control buffer (all but the
/// first are closed, SPEC R10.1).
const MAX_RECV_FDS: usize = 16;

const PAGE: u64 = capsr_common::consts::PAGE_SIZE;

/// Memory protection bits (independent of the libc values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Prot(u8);

impl Prot {
    pub const NONE: Prot = Prot(0);
    pub const READ: Prot = Prot(1);
    pub const WRITE: Prot = Prot(2);
    pub const EXEC: Prot = Prot(4);

    /// Protection of an ELF segment from its `p_flags`.
    pub fn from_pflags(flags: u32) -> Prot {
        use capsr_common::elf::{PF_R, PF_W, PF_X};
        let mut p = Prot::NONE;
        if flags & PF_R != 0 {
            p = p | Prot::READ;
        }
        if flags & PF_W != 0 {
            p = p | Prot::WRITE;
        }
        if flags & PF_X != 0 {
            p = p | Prot::EXEC;
        }
        p
    }

    /// True when every bit of `other` is set.
    pub fn has(self, other: Prot) -> bool {
        self.0 & other.0 == other.0
    }

    /// `self` without the bits of `other`.
    pub fn without(self, other: Prot) -> Prot {
        Prot(self.0 & !other.0)
    }

    fn to_libc(self) -> c_int {
        let mut p = libc::PROT_NONE;
        if self.has(Prot::READ) {
            p |= libc::PROT_READ;
        }
        if self.has(Prot::WRITE) {
            p |= libc::PROT_WRITE;
        }
        if self.has(Prot::EXEC) {
            p |= libc::PROT_EXEC;
        }
        p
    }
}

impl std::ops::BitOr for Prot {
    type Output = Prot;
    fn bitor(self, o: Prot) -> Prot {
        Prot(self.0 | o.0)
    }
}

fn last_err() -> io::Error {
    io::Error::last_os_error()
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

/// Wraps a descriptor returned by a successful syscall.
fn own_fd(fd: c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(last_err());
    }
    // SAFETY: `fd` was just returned by the kernel to this process and is
    // not owned by anything else; `OwnedFd` becomes its unique owner.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Kernel page size.
pub fn page_size() -> u64 {
    // SAFETY: sysconf has no memory-safety preconditions.
    let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(v).unwrap_or(0)
}

/// Effective uid of this process.
pub fn euid() -> u32 {
    // SAFETY: geteuid cannot fail and touches no memory.
    unsafe { libc::geteuid() }
}

/// `memfd_create(name, MFD_CLOEXEC | MFD_ALLOW_SEALING [| MFD_EXEC])`.
pub fn memfd_create(name: &str, exec: bool) -> io::Result<OwnedFd> {
    let cname = CString::new(name).map_err(|e| invalid(&format!("memfd name: {e}")))?;
    let mut flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    if exec {
        flags |= MFD_EXEC;
    }
    // SAFETY: `cname` is a valid NUL-terminated string that outlives the call.
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), flags) };
    own_fd(fd)
}

/// `fcntl(F_ADD_SEALS)`.
pub fn add_seals(fd: BorrowedFd<'_>, seals: u32) -> io::Result<()> {
    let seals = c_int::try_from(seals).map_err(|e| invalid(&format!("seal bits: {e}")))?;
    // SAFETY: F_ADD_SEALS takes an int argument and touches no user memory.
    let r = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) };
    if r < 0 {
        return Err(last_err());
    }
    Ok(())
}

/// `fcntl(F_GET_SEALS)`.
pub fn get_seals(fd: BorrowedFd<'_>) -> io::Result<u32> {
    // SAFETY: F_GET_SEALS takes no argument and touches no user memory.
    let r = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    if r < 0 {
        return Err(last_err());
    }
    Ok(r as u32)
}

/// Credentials of the peer of a connected unix socket (`SO_PEERCRED`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// Reads `SO_PEERCRED`.
pub fn peer_cred(s: &UnixStream) -> io::Result<PeerCred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is a properly sized and aligned `ucred` and `len` holds
    // its size; the kernel writes at most `len` bytes into it.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            ptr::from_mut(&mut cred).cast::<c_void>(),
            &mut len,
        )
    };
    if r < 0 {
        return Err(last_err());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(invalid("short SO_PEERCRED"));
    }
    Ok(PeerCred {
        pid: cred.pid,
        uid: cred.uid,
        gid: cred.gid,
    })
}

/// Control buffer with `cmsghdr` alignment.
struct CmsgBuf(Vec<u64>);

impl CmsgBuf {
    fn new(fds: usize) -> Self {
        let payload = (fds * size_of::<c_int>()) as u32;
        // SAFETY: CMSG_SPACE is pure arithmetic on its argument.
        let space = unsafe { libc::CMSG_SPACE(payload) } as usize;
        CmsgBuf(vec![0u64; space.div_ceil(8)])
    }
    fn len(&self) -> usize {
        self.0.len() * 8
    }
    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

/// Sends `data` with one `sendmsg`, attaching `fd` as `SCM_RIGHTS` when
/// given. Any bytes the first call did not take are written afterwards
/// without ancillary data. Uses `MSG_NOSIGNAL`.
pub fn send_with_fd(s: &UnixStream, data: &[u8], fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast::<c_void>(),
        iov_len: data.len(),
    };
    let mut cbuf = CmsgBuf::new(1);
    // SAFETY: an all-zero msghdr is a valid "no name, no control" header.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if let Some(fd) = fd {
        msg.msg_control = cbuf.ptr();
        msg.msg_controllen = cbuf.len() as _;
        // SAFETY: msg_control points at `cbuf`, which is large enough
        // (CMSG_SPACE of one int) and aligned for cmsghdr, so CMSG_FIRSTHDR
        // returns a pointer into it and CMSG_DATA has room for one int.
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            if c.is_null() {
                return Err(invalid("control buffer too small"));
            }
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(size_of::<c_int>() as u32) as _;
            ptr::write_unaligned(libc::CMSG_DATA(c).cast::<c_int>(), fd.as_raw_fd());
        }
    }
    // SAFETY: `msg` references `iov` (pointing into `data`) and `cbuf`, all
    // alive for the duration of the call; sendmsg only reads them.
    let n = unsafe { libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
    if n < 0 {
        return Err(last_err());
    }
    let n = n as usize;
    if n < data.len() {
        use std::io::Write;
        let mut w = s;
        w.write_all(&data[n..])?;
    }
    Ok(())
}

/// Result of one [`recv_with_fds`].
#[derive(Debug)]
pub struct Received {
    /// Bytes stored into the buffer (0 = orderly shutdown).
    pub len: usize,
    /// Every descriptor that arrived (owned, so dropping closes them).
    pub fds: Vec<OwnedFd>,
    /// `MSG_CTRUNC`: the kernel had to drop ancillary data.
    pub ctrunc: bool,
}

/// One `recvmsg(MSG_CMSG_CLOEXEC)` with room for several fds.
pub fn recv_with_fds(s: &UnixStream, buf: &mut [u8]) -> io::Result<Received> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast::<c_void>(),
        iov_len: buf.len(),
    };
    let mut cbuf = CmsgBuf::new(MAX_RECV_FDS);
    // SAFETY: an all-zero msghdr is a valid empty header.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.ptr();
    msg.msg_controllen = cbuf.len() as _;
    // SAFETY: `msg` references `iov` (pointing into `buf`) and `cbuf`, both
    // writable and alive for the call; the kernel writes within their lengths.
    let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(last_err());
    }
    let mut fds = Vec::new();
    // SAFETY: the kernel filled `cbuf` with well-formed cmsghdrs and set
    // msg_controllen; CMSG_FIRSTHDR/CMSG_NXTHDR stay within that length.
    // Every SCM_RIGHTS payload is an array of fds newly installed in this
    // process, so taking ownership of each is sound.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let header = libc::CMSG_LEN(0) as usize;
                let total = (*c).cmsg_len as usize;
                let count = total.saturating_sub(header) / size_of::<c_int>();
                let data = libc::CMSG_DATA(c).cast::<c_int>();
                for i in 0..count {
                    let fd = ptr::read_unaligned(data.add(i));
                    if fd >= 0 {
                        fds.push(OwnedFd::from_raw_fd(fd));
                    }
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    Ok(Received {
        len: n as usize,
        fds,
        ctrunc: msg.msg_flags & libc::MSG_CTRUNC != 0,
    })
}

/// Connects to a unix stream socket, giving up after `timeout` (a broker
/// whose listen backlog is full would otherwise block a blocking connect).
pub fn connect_unix(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is valid; we fill family and path.
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(invalid("socket path empty, too long or contains NUL"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    let addr_len = (size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: plain socket creation; the result is checked by own_fd.
    let fd = own_fd(unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: `addr` is a valid sockaddr_un of `addr_len` bytes.
        let r = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                ptr::from_ref(&addr).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        if r == 0 {
            break;
        }
        let e = last_err();
        match e.raw_os_error() {
            Some(libc::EINPROGRESS) => {
                wait_writable(&fd, deadline)?;
                break;
            }
            Some(libc::EAGAIN | libc::EINTR) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => return Err(e),
        }
    }
    // SAFETY: F_GETFL/F_SETFL on an fd we own; no memory is passed.
    unsafe {
        let fl = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if fl < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK) < 0 {
            return Err(last_err());
        }
    }
    Ok(UnixStream::from(fd))
}

fn wait_writable(fd: &OwnedFd, deadline: Instant) -> io::Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    let ms = c_int::try_from(left.as_millis()).unwrap_or(c_int::MAX);
    // SAFETY: `p` is one valid pollfd.
    let r = unsafe { libc::poll(&mut p, 1, ms) };
    if r < 0 {
        return Err(last_err());
    }
    if r == 0 {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
    }
    let mut err: c_int = 0;
    let mut len = size_of::<c_int>() as libc::socklen_t;
    // SAFETY: `err` is an int of `len` bytes.
    let r = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            ptr::from_mut(&mut err).cast::<c_void>(),
            &mut len,
        )
    };
    if r < 0 {
        return Err(last_err());
    }
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err));
    }
    Ok(())
}

/// 8 random bytes from `getrandom(2)`.
pub fn random_u64() -> io::Result<u64> {
    let mut b = [0u8; 8];
    // SAFETY: `b` is 8 writable bytes.
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast::<c_void>(), b.len(), 0) };
    if n != 8 {
        return Err(last_err());
    }
    Ok(u64::from_le_bytes(b))
}

/// Termination signals blocked in the calling thread (and every thread it
/// spawns afterwards), to be received synchronously with [`SignalSet::wait`].
pub struct SignalSet(libc::sigset_t);

/// Blocks SIGINT, SIGTERM and SIGHUP. Call before spawning threads.
pub fn block_termination_signals() -> io::Result<SignalSet> {
    // SAFETY: an all-zero sigset_t is initialized by sigemptyset below.
    let mut set: libc::sigset_t = unsafe { zeroed() };
    // SAFETY: `set` is a valid sigset_t; the signal numbers are valid.
    let r = unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut())
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r));
    }
    Ok(SignalSet(set))
}

impl SignalSet {
    /// Waits for one of the blocked signals; returns its number.
    pub fn wait(&self) -> io::Result<i32> {
        let mut sig: c_int = 0;
        // SAFETY: `self.0` is an initialized sigset_t and `sig` a valid int.
        let r = unsafe { libc::sigwait(&self.0, &mut sig) };
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
        Ok(sig)
    }
}

/// Instruction-cache maintenance after writing code bytes at `[addr, addr+len)`.
/// `x86_64`: nothing to do (coherent I/D caches). ARM64 port: clear the cache
/// for the range here before the page becomes executable (SPEC S11.2).
#[inline]
pub fn flush_icache(_addr: usize, _len: usize) {
    #[cfg(not(target_arch = "x86_64"))]
    compile_error!("port: implement instruction-cache maintenance (SPEC S11.2) for this architecture");
}

/// What backs a tracked page of a [`Reservation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    /// Still the `PROT_NONE` reservation.
    Reserved,
    /// `MAP_SHARED` of a file (the sealed memfd); never writable.
    Shared,
    /// `MAP_PRIVATE` of a file (copy-on-write).
    Private,
    /// `MAP_PRIVATE | MAP_ANONYMOUS` (zero pages).
    Anonymous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    prot: Prot,
    backing: Backing,
}

/// A `PROT_NONE` address-space reservation plus every mapping made inside it.
/// Dropping it unmaps the whole range.
#[derive(Debug)]
pub struct Reservation {
    base: usize,
    len: usize,
    /// start page -> (end page, area); covers `[0, len / PAGE)` exactly.
    areas: BTreeMap<u64, (u64, Area)>,
}

impl Reservation {
    /// Reserves `len` bytes (a non-zero multiple of the page size) at an
    /// address chosen by the kernel (ASLR preserved, SPEC R4.5).
    pub fn new(len: u64) -> io::Result<Self> {
        if len == 0 || !len.is_multiple_of(PAGE) {
            return Err(invalid("reservation length must be a non-zero page multiple"));
        }
        let ulen = usize::try_from(len).map_err(|e| invalid(&format!("reservation length: {e}")))?;
        // SAFETY: addr NULL lets the kernel pick a free range, so this cannot
        // replace any existing mapping; no fd is involved.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                ulen,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(last_err());
        }
        let mut areas = BTreeMap::new();
        areas.insert(
            0,
            (
                len / PAGE,
                Area {
                    prot: Prot::NONE,
                    backing: Backing::Reserved,
                },
            ),
        );
        Ok(Reservation {
            base: p as usize,
            len: ulen,
            areas,
        })
    }

    /// Base address `B`.
    pub fn base(&self) -> u64 {
        self.base as u64
    }

    /// Reserved bytes.
    pub fn len(&self) -> u64 {
        self.len as u64
    }

    /// Always false (a reservation is never empty).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn pages(&self) -> u64 {
        self.len as u64 / PAGE
    }

    /// Address and byte length of pages `[page, page + npages)`, checked to
    /// lie inside the reservation.
    fn page_range(&self, page: u64, npages: u64) -> io::Result<(usize, usize)> {
        let end = page
            .checked_add(npages)
            .ok_or_else(|| invalid("page range overflow"))?;
        if npages == 0 || end > self.pages() {
            return Err(invalid("page range outside the reservation"));
        }
        let off = (page * PAGE) as usize;
        Ok((self.base + off, (npages * PAGE) as usize))
    }

    fn byte_range(&self, off: u64, len: u64) -> io::Result<(u64, u64)> {
        let end = off
            .checked_add(len)
            .ok_or_else(|| invalid("byte range overflow"))?;
        if end > self.len as u64 {
            return Err(invalid("byte range outside the reservation"));
        }
        Ok((off, end))
    }

    fn split_at(&mut self, p: u64) {
        let hit = self.areas.range(..=p).next_back().map(|(&s, &(e, a))| (s, e, a));
        if let Some((s, e, a)) = hit {
            if s < p && p < e {
                self.areas.insert(s, (p, a));
                self.areas.insert(p, (e, a));
            }
        }
    }

    fn set_area(&mut self, start: u64, end: u64, area: Area) {
        self.split_at(start);
        self.split_at(end);
        let keys: Vec<u64> = self.areas.range(start..end).map(|(k, _)| *k).collect();
        for k in keys {
            self.areas.remove(&k);
        }
        let mut s = start;
        let mut e = end;
        if let Some((&ls, &(le, la))) = self.areas.range(..start).next_back() {
            if le == start && la == area {
                self.areas.remove(&ls);
                s = ls;
            }
        }
        if let Some(&(re, ra)) = self.areas.get(&end) {
            if ra == area {
                self.areas.remove(&end);
                e = re;
            }
        }
        self.areas.insert(s, (e, area));
    }

    /// Areas overlapping pages `[start, end)`, clipped to it.
    fn areas_in(&self, start: u64, end: u64) -> Vec<(u64, u64, Area)> {
        let mut v = Vec::new();
        let first = self.areas.range(..=start).next_back().map_or(0, |(&k, _)| k);
        for (&s, &(e, a)) in self.areas.range(first..end) {
            if e > start {
                v.push((s.max(start), e.min(end), a));
            }
        }
        v
    }

    fn all_pages(&self, start: u64, end: u64, ok: impl Fn(Area) -> bool) -> bool {
        start < end && {
            let v = self.areas_in(start, end);
            let covered: u64 = v.iter().map(|(s, e, _)| e - s).sum();
            covered == end - start && v.iter().all(|(_, _, a)| ok(*a))
        }
    }

    /// Backing and protection of page `page`.
    pub fn page_state(&self, page: u64) -> Option<(Backing, Prot)> {
        self.areas
            .range(..=page)
            .next_back()
            .filter(|(_, (e, _))| page < *e)
            .map(|(_, (_, a))| (a.backing, a.prot))
    }

    /// Puts pages back to `PROT_NONE` reservation state after a failed
    /// `MAP_FIXED` (which may have removed the old mapping).
    fn re_reserve(&mut self, addr: usize, len: usize, page: u64, npages: u64) {
        // SAFETY: [addr, addr+len) lies inside this reservation (checked by
        // the caller via page_range); replacing it with PROT_NONE anonymous
        // memory only affects pages this object owns.
        let p = unsafe {
            libc::mmap(
                addr as *mut c_void,
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        let _ = p;
        self.set_area(
            page,
            page + npages,
            Area {
                prot: Prot::NONE,
                backing: Backing::Reserved,
            },
        );
    }

    /// Maps `npages` pages of `fd` starting at byte `offset` over pages
    /// `[page, page + npages)` of the reservation with `MAP_FIXED`.
    /// `shared` selects `MAP_SHARED` (refused with `PROT_WRITE`, SPEC R4.7)
    /// versus `MAP_PRIVATE`.
    pub fn map_file(
        &mut self,
        page: u64,
        npages: u64,
        fd: BorrowedFd<'_>,
        offset: u64,
        prot: Prot,
        shared: bool,
    ) -> io::Result<()> {
        if shared && prot.has(Prot::WRITE) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "shared mappings are never writable",
            ));
        }
        if !offset.is_multiple_of(PAGE) {
            return Err(invalid("file offset not page aligned"));
        }
        let off = libc::off_t::try_from(offset).map_err(|e| invalid(&format!("file offset: {e}")))?;
        let (addr, len) = self.page_range(page, npages)?;
        let flags = libc::MAP_FIXED
            | if shared {
                libc::MAP_SHARED
            } else {
                libc::MAP_PRIVATE
            };
        // SAFETY: [addr, addr+len) is inside this reservation (page_range),
        // so MAP_FIXED replaces only pages this object owns; `&mut self`
        // guarantees no slice handed out by `bytes` is alive.
        let p = unsafe {
            libc::mmap(
                addr as *mut c_void,
                len,
                prot.to_libc(),
                flags,
                fd.as_raw_fd(),
                off,
            )
        };
        if p == libc::MAP_FAILED {
            let e = last_err();
            self.re_reserve(addr, len, page, npages);
            return Err(e);
        }
        let backing = if shared { Backing::Shared } else { Backing::Private };
        self.set_area(page, page + npages, Area { prot, backing });
        Ok(())
    }

    /// Maps zero pages over `[page, page + npages)`.
    pub fn map_anon(&mut self, page: u64, npages: u64, prot: Prot) -> io::Result<()> {
        let (addr, len) = self.page_range(page, npages)?;
        // SAFETY: as in map_file: the range is inside this reservation.
        let p = unsafe {
            libc::mmap(
                addr as *mut c_void,
                len,
                prot.to_libc(),
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            let e = last_err();
            self.re_reserve(addr, len, page, npages);
            return Err(e);
        }
        self.set_area(
            page,
            page + npages,
            Area {
                prot,
                backing: Backing::Anonymous,
            },
        );
        Ok(())
    }

    /// `mprotect` of mapped pages. Refuses to add `PROT_WRITE` to shared
    /// pages (SPEC R4.7) and to touch reserved (unmapped) pages.
    pub fn protect(&mut self, page: u64, npages: u64, prot: Prot) -> io::Result<()> {
        let (addr, len) = self.page_range(page, npages)?;
        let end = page + npages;
        let areas = self.areas_in(page, end);
        if areas.iter().any(|(_, _, a)| {
            a.backing == Backing::Reserved || (a.backing == Backing::Shared && prot.has(Prot::WRITE))
        }) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "mprotect would touch reserved pages or make shared pages writable",
            ));
        }
        if prot.has(Prot::EXEC) {
            flush_icache(addr, len);
        }
        // SAFETY: the range is inside this reservation and fully mapped.
        let r = unsafe { libc::mprotect(addr as *mut c_void, len, prot.to_libc()) };
        if r != 0 {
            return Err(last_err());
        }
        for (s, e, a) in areas {
            self.set_area(
                s,
                e,
                Area {
                    prot,
                    backing: a.backing,
                },
            );
        }
        Ok(())
    }

    /// Read-only view of `[off, off + len)`; every page must be mapped
    /// readable. Shared pages come only from a memfd whose `F_SEAL_WRITE`
    /// the caller checked, so their content cannot change under the slice.
    pub fn bytes(&self, off: u64, len: u64) -> io::Result<&[u8]> {
        let (s, e) = self.byte_range(off, len)?;
        if len == 0 {
            return Ok(&[]);
        }
        let (p0, p1) = (s / PAGE, e.div_ceil(PAGE));
        if !self.all_pages(p0, p1, |a| {
            a.prot.has(Prot::READ) && a.backing != Backing::Reserved
        }) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read of unmapped or unreadable pages",
            ));
        }
        // SAFETY: the range is inside the reservation and every page of it
        // is mapped PROT_READ (tracked above). The slice borrows `self`, so
        // no `&mut self` method (map, write, call) can run while it lives.
        Ok(unsafe { std::slice::from_raw_parts((self.base + s as usize) as *const u8, len as usize) })
    }

    /// Bytes readable contiguously from `off` (0 if `off` is not readable).
    pub fn readable_from(&self, off: u64) -> u64 {
        if off >= self.len as u64 {
            return 0;
        }
        let mut page = off / PAGE;
        let mut end = page;
        while let Some((b, p)) = self.page_state(page) {
            if b == Backing::Reserved || !p.has(Prot::READ) {
                break;
            }
            let (_, (e, _)) = self.areas.range(..=page).next_back().expect("tracked");
            end = *e;
            page = *e;
            if page >= self.pages() {
                break;
            }
        }
        (end * PAGE).saturating_sub(off)
    }

    /// Writes `data` at `off`; every page must be privately mapped and
    /// writable (never a shared page).
    pub fn write(&mut self, off: u64, data: &[u8]) -> io::Result<()> {
        let (s, e) = self.byte_range(off, data.len() as u64)?;
        if data.is_empty() {
            return Ok(());
        }
        let (p0, p1) = (s / PAGE, e.div_ceil(PAGE));
        if !self.all_pages(p0, p1, |a| {
            a.prot.has(Prot::WRITE) && matches!(a.backing, Backing::Private | Backing::Anonymous)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "write to pages that are not private and writable",
            ));
        }
        // SAFETY: the destination lies inside the reservation on pages
        // tracked as private and writable; `&mut self` excludes live slices.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), (self.base + s as usize) as *mut u8, data.len());
        }
        Ok(())
    }

    fn exec_addr(&self, off: u64) -> io::Result<usize> {
        let page = off / PAGE;
        match self.page_state(page) {
            Some((Backing::Shared | Backing::Private, p)) if p.has(Prot::EXEC) && p.has(Prot::READ) => {
                Ok(self.base + off as usize)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "call target is not in an executable mapping of the image",
            )),
        }
    }

    /// Calls `const void *f(const void *arg)` at image offset `off` and
    /// returns the result as an address.
    ///
    /// The image is the runtime the operator asked to run: once its bytes
    /// are verified (or deliberately not, `--verify none`), executing it is
    /// the purpose of the loader. What this method guarantees is that the
    /// target is inside an executable mapping of this reservation.
    pub fn call_ptr_arg<T>(&mut self, off: u64, arg: &'static T) -> io::Result<u64> {
        let a = self.exec_addr(off)?;
        // SAFETY: `a` is inside an executable mapping of the image (checked);
        // the runtime ABI (rt/core.h) gives this entry point the C signature
        // `const void *(const void *)`; `arg` is 'static, so the image may
        // keep the pointer (the shim stores it in its .bss).
        let r = unsafe {
            let f: extern "C" fn(*const c_void) -> *const c_void = std::mem::transmute(a);
            f(ptr::from_ref(arg).cast())
        };
        Ok(r as u64)
    }

    /// Calls `T f(void)` returning a pointer-sized value.
    pub fn call_ptr(&mut self, off: u64) -> io::Result<u64> {
        let a = self.exec_addr(off)?;
        // SAFETY: as in call_ptr_arg; ABI `const char *(void)`.
        let r = unsafe {
            let f: extern "C" fn() -> *const c_void = std::mem::transmute(a);
            f()
        };
        Ok(r as u64)
    }

    /// Calls `uint64_t f(void)`.
    pub fn call_u64(&mut self, off: u64) -> io::Result<u64> {
        let a = self.exec_addr(off)?;
        // SAFETY: as in call_ptr_arg; ABI `uint64_t (void)`.
        let r = unsafe {
            let f: extern "C" fn() -> u64 = std::mem::transmute(a);
            f()
        };
        Ok(r)
    }

    /// Calls `uint64_t f(uint64_t)`.
    pub fn call_u64_u64(&mut self, off: u64, x: u64) -> io::Result<u64> {
        let a = self.exec_addr(off)?;
        // SAFETY: as in call_ptr_arg; ABI `uint64_t (uint64_t)`.
        let r = unsafe {
            let f: extern "C" fn(u64) -> u64 = std::mem::transmute(a);
            f(x)
        };
        Ok(r)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // SAFETY: [base, base+len) is the range this object reserved; every
        // mapping inside it was made MAP_FIXED by this object, and no slice
        // into it can outlive `self`.
        unsafe {
            libc::munmap(self.base as *mut c_void, self.len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, io::Write, os::fd::AsFd};

    #[test]
    fn reservation_tracks_and_refuses() {
        let mut r = Reservation::new(8 * PAGE).unwrap();
        assert!(r.bytes(0, 1).is_err(), "reserved pages are unreadable");
        r.map_anon(2, 2, Prot::READ | Prot::WRITE).unwrap();
        r.write(2 * PAGE + 5, &[7, 8, 9]).unwrap();
        assert_eq!(r.bytes(2 * PAGE + 5, 3).unwrap(), &[7, 8, 9]);
        assert!(
            r.bytes(2 * PAGE, 2 * PAGE + 1).is_err(),
            "crosses into reserved page 4"
        );
        assert_eq!(r.readable_from(2 * PAGE + 10), 2 * PAGE - 10);
        r.protect(2, 2, Prot::READ).unwrap();
        assert!(r.write(2 * PAGE, &[1]).is_err(), "read-only now");
        assert!(r.map_anon(7, 2, Prot::READ).is_err(), "outside the reservation");
        assert!(r.map_anon(u64::MAX, 2, Prot::READ).is_err());
        assert!(r.protect(0, 1, Prot::READ).is_err(), "reserved page");
        assert!(r.call_u64(2 * PAGE).is_err(), "not executable");

        // A file mapped shared can never become writable.
        let dir = std::env::temp_dir().join(format!("capsr-sys-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        let mut f = File::create(&p).unwrap();
        f.write_all(&vec![0xabu8; PAGE as usize]).unwrap();
        drop(f);
        let f = File::open(&p).unwrap();
        assert!(r
            .map_file(5, 1, f.as_fd(), 0, Prot::READ | Prot::WRITE, true)
            .is_err());
        r.map_file(5, 1, f.as_fd(), 0, Prot::READ, true).unwrap();
        assert_eq!(r.page_state(5), Some((Backing::Shared, Prot::READ)));
        assert!(r.protect(5, 1, Prot::READ | Prot::WRITE).is_err());
        assert!(r.write(5 * PAGE, &[0]).is_err());
        assert_eq!(r.bytes(5 * PAGE, 4).unwrap(), &[0xab; 4]);
        // Private CoW over the same page is writable and leaves the file alone.
        r.map_file(5, 1, f.as_fd(), 0, Prot::READ | Prot::WRITE, false)
            .unwrap();
        r.write(5 * PAGE, &[1]).unwrap();
        assert_eq!(std::fs::read(&p).unwrap()[0], 0xab);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prot_from_flags() {
        assert_eq!(Prot::from_pflags(5), Prot::READ | Prot::EXEC);
        assert_eq!(Prot::from_pflags(6), Prot::READ | Prot::WRITE);
        assert!(!Prot::from_pflags(4).has(Prot::WRITE));
    }
}
