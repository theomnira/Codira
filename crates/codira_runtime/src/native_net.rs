//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The TCP and UDP services of `std/net/net.code`: connect, listen and
//!   accept; read, write and shut down a connection; send and receive
//!   datagrams; timeouts, `TCP_NODELAY`, and the local and peer addresses.
//!
//! Every entry point that touches the network is here, in one module, so a
//! capability layer can gate them together (`codira_net_*`).
//!
//! **Blocking.** Every call that can wait (name resolution, connect, accept,
//! read, write, send, receive) runs through `tasks::blocking_io`, as the file
//! services do: the calling task releases its worker, so other tasks run, and
//! the thread is parked for the collector, so a collection never waits for a
//! network peer. The buffers passed are memory the caller keeps alive (a
//! byte array or stack memory); nothing here touches the GC heap meanwhile.
//! A read with a timeout (`codira_net_set_timeout`) waits at most that long.
//!
//! **Handles.** A socket is a positive `i64` from a generation-checked table
//! (`native_handles`, its own kind tag): a closed or forged handle is refused,
//! and a handle of the wrong kind of socket (a listener where a connection is
//! needed) is `NET_ERR_WRONG_KIND`. Closing a handle while another task is
//! blocked in a call on it makes that call return (the socket is shut down
//! first), as `close(2)` alone would not on Linux.
//!
//! **Addresses** are `(addr, len)` UTF-8 host text (a name, `127.0.0.1`,
//! `::1`) and a port; results are text `host:port` (`[::1]:80` for IPv6).
//! Names are resolved with the system resolver (`getaddrinfo`), which blocks;
//! the first address that works is used for connect.
//!
//! Conventions otherwise are those of `native_fs`: a result is a count or a
//! handle, or a negative `NET_ERR_*` code; `codira_net_last_os_error` has the
//! OS error of the thread's last failure.

use std::{
    cell::Cell,
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
#[cfg(target_os = "linux")]
use std::{os::fd::AsRawFd, sync::OnceLock, time::Instant};

use parking_lot::Mutex;

#[cfg(target_os = "linux")]
use crate::tasks::{Interest, Source};
use crate::{
    native_handles::HandleTable, tasks::blocking_io, FunctionDefinition, IntoFunctionDefinition,
};

/// An address, length, port or option was refused.
pub const NET_ERR_INVALID_ARGUMENT: i32 = -1;
/// The name did not resolve.
pub const NET_ERR_RESOLVE: i32 = -2;
/// The peer refused the connection.
pub const NET_ERR_REFUSED: i32 = -3;
/// The operation timed out.
pub const NET_ERR_TIMED_OUT: i32 = -4;
/// The address is already in use.
pub const NET_ERR_ADDRESS_IN_USE: i32 = -5;
/// The connection was reset or aborted by the peer.
pub const NET_ERR_RESET: i32 = -6;
/// The connection is closed for writing (a broken pipe).
pub const NET_ERR_BROKEN_PIPE: i32 = -7;
/// The handle is not a live socket.
pub const NET_ERR_BAD_HANDLE: i32 = -8;
/// The handle is a socket of another kind than the call needs.
pub const NET_ERR_WRONG_KIND: i32 = -9;
/// The socket is not connected.
pub const NET_ERR_NOT_CONNECTED: i32 = -10;
/// The permission to use the address or port was refused.
pub const NET_ERR_PERMISSION_DENIED: i32 = -11;
/// The network or host is unreachable.
pub const NET_ERR_UNREACHABLE: i32 = -12;
/// The table of sockets is full.
pub const NET_ERR_LIMIT: i32 = -13;
/// Any other failure; see `codira_net_last_os_error`.
pub const NET_ERR_OTHER: i32 = -14;

/// `codira_net_shutdown`: stop reading.
pub const NET_SHUT_READ: u32 = 0;
/// `codira_net_shutdown`: stop writing (the peer reads end-of-file).
pub const NET_SHUT_WRITE: u32 = 1;
/// `codira_net_shutdown`: both.
pub const NET_SHUT_BOTH: u32 = 2;

enum Socket {
    Listener(TcpListener),
    Stream(Stream),
    Udp(UdpSocket),
}

/// A connection. It derefs to the `TcpStream`.
struct Stream {
    /// Its registration with the I/O reactor, made when a fiber first has to
    /// wait on it. Before `tcp`, so that it is dropped while the descriptor
    /// is still open.
    #[cfg(target_os = "linux")]
    source: OnceLock<Option<Arc<Source>>>,
    /// The read and write timeouts the socket has, in milliseconds (0: none),
    /// by `Interest`: setting them again costs no call, and a fiber bounds its
    /// own wait by them (the socket's bound only a call that blocks).
    timeouts: [AtomicU64; 2],
    tcp: TcpStream,
}

impl Stream {
    fn socket(tcp: TcpStream) -> Socket {
        Socket::Stream(Stream {
            #[cfg(target_os = "linux")]
            source: OnceLock::new(),
            timeouts: [AtomicU64::new(0), AtomicU64::new(0)],
            tcp,
        })
    }

    /// Sets the socket's timeouts, which a server does before every request:
    /// ones it already has cost no system call.
    fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) -> io::Result<()> {
        let millis = |limit: Option<Duration>| limit.map_or(0, |limit| limit.as_millis() as u64);
        let [held_read, held_write] = &self.timeouts;
        if held_read.load(Ordering::Relaxed) != millis(read) {
            self.tcp.set_read_timeout(read)?;
            held_read.store(millis(read), Ordering::Relaxed);
        }
        if held_write.load(Ordering::Relaxed) != millis(write) {
            self.tcp.set_write_timeout(write)?;
            held_write.store(millis(write), Ordering::Relaxed);
        }
        Ok(())
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        if crate::tasks::on_fiber() {
            let fd = self.tcp.as_raw_fd();
            // SAFETY: `buf` is writable for its length, and the socket is open.
            if let Some(result) = self.on_reactor(Interest::Read, || unsafe {
                libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT)
            }) {
                return result;
            }
        }
        blocking_io(|| (&self.tcp).read(buf))
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        if crate::tasks::on_fiber() {
            let fd = self.tcp.as_raw_fd();
            let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
            // SAFETY: `buf` is readable for its length, and the socket is open.
            if let Some(result) = self.on_reactor(Interest::Write, || unsafe {
                libc::send(fd, buf.as_ptr().cast(), buf.len(), flags)
            }) {
                return result;
            }
        }
        blocking_io(|| (&self.tcp).write(buf))
    }

    /// Makes a call that does not block, suspending the fiber while it would.
    /// `None` when the socket cannot be registered with the reactor.
    #[cfg(target_os = "linux")]
    fn on_reactor(
        &self,
        interest: Interest,
        mut call: impl FnMut() -> isize,
    ) -> Option<io::Result<usize>> {
        let mut deadline = None;
        loop {
            if let Ok(count) = usize::try_from(call()) {
                // A connection that is always ready must still let the other
                // fibers of its worker run.
                if count_call() % 64 == 63 {
                    crate::tasks::fiber_yield();
                }
                return Some(Ok(count));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Some(Err(error));
            }
            let source = self
                .source
                .get_or_init(|| Source::register(self.tcp.as_raw_fd()))
                .as_ref()?;
            if deadline.is_none() {
                let millis = self.timeouts[interest as usize].load(Ordering::Relaxed);
                deadline = (millis > 0).then(|| Instant::now() + Duration::from_millis(millis));
            }
            if !source.wait(interest, deadline) {
                return Some(Err(io::ErrorKind::WouldBlock.into()));
            }
        }
    }
}

/// Counts the reactor calls of this thread that succeeded at once. Never
/// inlined, as every thread-local on a fiber's path (`with_last_os_error`).
#[cfg(target_os = "linux")]
#[inline(never)]
fn count_call() -> u32 {
    thread_local!(static CALLS: Cell<u32> = const { Cell::new(0) });
    CALLS.with(|calls| calls.replace(calls.get().wrapping_add(1)))
}

impl std::ops::Deref for Stream {
    type Target = TcpStream;

    fn deref(&self) -> &TcpStream {
        &self.tcp
    }
}

static SOCKETS: Mutex<HandleTable<Arc<Socket>>> = Mutex::new(HandleTable::new(8));

thread_local! {
    static LAST_OS_ERROR: Cell<i32> = const { Cell::new(0) };
}

// Accessed only through accessors that are never inlined: a task on a
// fiber may suspend between two accesses and resume on another thread, and
// an inlined access could reuse the previous thread's address (see
// `tasks::fiber`).
#[inline(never)]
fn with_last_os_error<R>(f: impl FnOnce(&Cell<i32>) -> R) -> R {
    LAST_OS_ERROR.with(f)
}

/// Exchanges the thread's last OS error with `state`: a switch to or from a
/// fiber (`tasks::fiber`), whose error is its own.
pub(crate) fn swap_fiber_os_error(state: &mut i32) {
    *state = with_last_os_error(|last| last.replace(*state));
}

fn error_code(error: &io::Error) -> i32 {
    with_last_os_error(|last| last.set(error.raw_os_error().unwrap_or(0)));
    use io::ErrorKind::*;
    match error.kind() {
        ConnectionRefused => NET_ERR_REFUSED,
        TimedOut | WouldBlock => NET_ERR_TIMED_OUT,
        AddrInUse | AddrNotAvailable => NET_ERR_ADDRESS_IN_USE,
        ConnectionReset | ConnectionAborted => NET_ERR_RESET,
        BrokenPipe => NET_ERR_BROKEN_PIPE,
        NotConnected => NET_ERR_NOT_CONNECTED,
        PermissionDenied => NET_ERR_PERMISSION_DENIED,
        InvalidInput | InvalidData => NET_ERR_INVALID_ARGUMENT,
        HostUnreachable | NetworkUnreachable | NetworkDown => NET_ERR_UNREACHABLE,
        _ => NET_ERR_OTHER,
    }
}

fn refuse(code: i32) -> i32 {
    with_last_os_error(|last| last.set(0));
    code
}

/// # Safety
///
/// When the checks pass the range must be readable.
unsafe fn text<'a>(addr: usize, len: usize) -> Option<&'a str> {
    if len > 1024 || (addr == 0 && len != 0) {
        return None;
    }
    let bytes: &[u8] = if len == 0 {
        &[]
    } else {
        // Safety: the caller's contract.
        unsafe { std::slice::from_raw_parts(addr as *const u8, len) }
    };
    std::str::from_utf8(bytes).ok()
}

fn socket_for(handle: i64) -> Result<Arc<Socket>, i32> {
    SOCKETS
        .lock()
        .get(handle)
        .cloned()
        .ok_or_else(|| refuse(NET_ERR_BAD_HANDLE))
}

fn register(socket: Socket) -> i64 {
    match SOCKETS.lock().insert(Arc::new(socket)) {
        Ok(handle) => handle,
        Err(_) => i64::from(refuse(NET_ERR_LIMIT)),
    }
}

/// Resolves `host:port` (blocking).
fn resolve(host: &str, port: u32) -> Result<Vec<SocketAddr>, i32> {
    let Ok(port) = u16::try_from(port) else {
        return Err(refuse(NET_ERR_INVALID_ARGUMENT));
    };
    if host.is_empty() || host.contains('\0') {
        return Err(refuse(NET_ERR_INVALID_ARGUMENT));
    }
    match blocking_io(|| {
        (host, port)
            .to_socket_addrs()
            .map(Iterator::collect::<Vec<_>>)
    }) {
        Ok(addrs) if !addrs.is_empty() => Ok(addrs),
        Ok(_) => Err(refuse(NET_ERR_RESOLVE)),
        Err(error) => {
            with_last_os_error(|last| last.set(error.raw_os_error().unwrap_or(0)));
            Err(NET_ERR_RESOLVE)
        }
    }
}

fn timeout_of(millis: i64) -> Option<Duration> {
    u64::try_from(millis)
        .ok()
        .filter(|m| *m > 0)
        .map(Duration::from_millis)
}

/// Connects to `host:port`; `timeout_ms` of 0 or less waits as long as the
/// system does. Returns a connection handle or a negative error.
pub extern "C" fn codira_net_tcp_connect(
    host_addr: usize,
    host_len: usize,
    port: u32,
    timeout_ms: i64,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(host) = (unsafe { text(host_addr, host_len) }) else {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    };
    let addrs = match resolve(host, port) {
        Ok(addrs) => addrs,
        Err(code) => return i64::from(code),
    };
    let mut last = NET_ERR_OTHER;
    for addr in addrs {
        let attempt = blocking_io(|| match timeout_of(timeout_ms) {
            Some(limit) => TcpStream::connect_timeout(&addr, limit),
            None => TcpStream::connect(addr),
        });
        match attempt {
            Ok(stream) => return register(Stream::socket(stream)),
            Err(error) => last = error_code(&error),
        }
    }
    i64::from(last)
}

/// Listens on `host:port` (port 0 picks a free one; see
/// `codira_net_local_port`). Returns a listener handle or a negative error.
pub extern "C" fn codira_net_tcp_listen(host_addr: usize, host_len: usize, port: u32) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(host) = (unsafe { text(host_addr, host_len) }) else {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    };
    let addrs = match resolve(host, port) {
        Ok(addrs) => addrs,
        Err(code) => return i64::from(code),
    };
    match blocking_io(|| TcpListener::bind(&addrs[..])) {
        Ok(listener) => register(Socket::Listener(listener)),
        Err(error) => i64::from(error_code(&error)),
    }
}

/// Waits for a connection on a listener (`timeout_ms` bounds nothing here:
/// close the listener to end a blocked accept). Returns a connection handle.
pub extern "C" fn codira_net_tcp_accept(listener: i64) -> i64 {
    let socket = match socket_for(listener) {
        Ok(socket) => socket,
        Err(code) => return i64::from(code),
    };
    let Socket::Listener(inner) = &*socket else {
        return i64::from(refuse(NET_ERR_WRONG_KIND));
    };
    match blocking_io(|| inner.accept()) {
        // Closing the listener wakes this call, on some systems with a
        // connection of its own (`wake_listener`): a connection accepted on a
        // listener that is closed by now is dropped, and the call fails as a
        // call on a closed handle does.
        Ok(_) if SOCKETS.lock().get(listener).is_none() => i64::from(refuse(NET_ERR_BAD_HANDLE)),
        Ok((stream, _)) => register(Stream::socket(stream)),
        Err(error) => i64::from(error_code(&error)),
    }
}

fn check_buffer(addr: usize, len: usize) -> bool {
    isize::try_from(len).is_ok() && !(addr == 0 && len != 0)
}

/// Reads up to `len` bytes from a connection into `buf_addr`. Returns the
/// count, `0` at end-of-file (the peer shut down its writing side), or a
/// negative error (`NET_ERR_TIMED_OUT` after a read timeout).
pub extern "C" fn codira_net_read(handle: i64, buf_addr: usize, len: usize) -> i64 {
    if !check_buffer(buf_addr, len) {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    }
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return i64::from(code),
    };
    let Socket::Stream(stream) = &*socket else {
        return i64::from(refuse(NET_ERR_WRONG_KIND));
    };
    if len == 0 {
        return 0;
    }
    // Safety: the program passes `len` writable bytes it keeps alive.
    let buf = unsafe { std::slice::from_raw_parts_mut(buf_addr as *mut u8, len) };
    loop {
        match stream.read(buf) {
            Ok(n) => return n as i64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return i64::from(error_code(&error)),
        }
    }
}

/// Writes up to `len` bytes to a connection; may write fewer. Returns the
/// count or a negative error.
pub extern "C" fn codira_net_write(handle: i64, buf_addr: usize, len: usize) -> i64 {
    if !check_buffer(buf_addr, len) {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    }
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return i64::from(code),
    };
    let Socket::Stream(stream) = &*socket else {
        return i64::from(refuse(NET_ERR_WRONG_KIND));
    };
    if len == 0 {
        return 0;
    }
    // Safety: the program passes `len` readable bytes it keeps alive.
    let buf = unsafe { std::slice::from_raw_parts(buf_addr as *const u8, len) };
    loop {
        match stream.write(buf) {
            Ok(n) => return n as i64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return i64::from(error_code(&error)),
        }
    }
}

/// Shuts down one or both directions of a connection (`NET_SHUT_*`). Shutting
/// down writing sends the peer end-of-file while the connection can still be
/// read. Returns `0` or a negative error.
pub extern "C" fn codira_net_shutdown(handle: i64, how: u32) -> i32 {
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return code,
    };
    let how = match how {
        NET_SHUT_READ => Shutdown::Read,
        NET_SHUT_WRITE => Shutdown::Write,
        NET_SHUT_BOTH => Shutdown::Both,
        _ => return refuse(NET_ERR_INVALID_ARGUMENT),
    };
    let Socket::Stream(stream) = &*socket else {
        return refuse(NET_ERR_WRONG_KIND);
    };
    match stream.shutdown(how) {
        Ok(()) => 0,
        Err(error) => error_code(&error),
    }
}

/// Sets how long a read and a write may wait, in milliseconds; 0 or less
/// means forever. Works on connections and datagram sockets.
pub extern "C" fn codira_net_set_timeout(handle: i64, read_ms: i64, write_ms: i64) -> i32 {
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return code,
    };
    let (read, write) = (timeout_of(read_ms), timeout_of(write_ms));
    let result = match &*socket {
        Socket::Stream(s) => s.set_timeouts(read, write),
        Socket::Udp(s) => s
            .set_read_timeout(read)
            .and_then(|()| s.set_write_timeout(write)),
        Socket::Listener(_) => return refuse(NET_ERR_WRONG_KIND),
    };
    match result {
        Ok(()) => 0,
        Err(error) => error_code(&error),
    }
}

/// Turns `TCP_NODELAY` (no Nagle batching of small writes) on or off.
pub extern "C" fn codira_net_set_nodelay(handle: i64, on: u32) -> i32 {
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return code,
    };
    let Socket::Stream(stream) = &*socket else {
        return refuse(NET_ERR_WRONG_KIND);
    };
    match stream.set_nodelay(on != 0) {
        Ok(()) => 0,
        Err(error) => error_code(&error),
    }
}

fn local_of(socket: &Socket) -> io::Result<SocketAddr> {
    match socket {
        Socket::Listener(s) => s.local_addr(),
        Socket::Stream(s) => s.local_addr(),
        Socket::Udp(s) => s.local_addr(),
    }
}

/// The local port of a socket (for a listener or datagram socket bound to
/// port 0, the one the system chose), or a negative error.
pub extern "C" fn codira_net_local_port(handle: i64) -> i64 {
    match socket_for(handle) {
        Ok(socket) => match local_of(&socket) {
            Ok(addr) => i64::from(addr.port()),
            Err(error) => i64::from(error_code(&error)),
        },
        Err(code) => i64::from(code),
    }
}

fn give(value: &str, buf_addr: usize, cap: usize) -> i64 {
    if buf_addr != 0 && cap != 0 {
        let n = value.len().min(cap);
        // Safety: the program passes `cap` writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf_addr as *mut u8, n) };
    }
    value.len() as i64
}

/// The socket's local address as `host:port` text: its length, copied (cut at
/// `cap`) to `buf_addr`.
pub extern "C" fn codira_net_local_addr(handle: i64, buf_addr: usize, cap: usize) -> i64 {
    match socket_for(handle) {
        Ok(socket) => match local_of(&socket) {
            Ok(addr) => give(&addr.to_string(), buf_addr, cap),
            Err(error) => i64::from(error_code(&error)),
        },
        Err(code) => i64::from(code),
    }
}

/// The address of the peer of a connection as `host:port` text.
pub extern "C" fn codira_net_peer_addr(handle: i64, buf_addr: usize, cap: usize) -> i64 {
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return i64::from(code),
    };
    let result = match &*socket {
        Socket::Stream(s) => s.peer_addr(),
        Socket::Udp(s) => s.peer_addr(),
        Socket::Listener(_) => return i64::from(refuse(NET_ERR_WRONG_KIND)),
    };
    match result {
        Ok(addr) => give(&addr.to_string(), buf_addr, cap),
        Err(error) => i64::from(error_code(&error)),
    }
}

/// Binds a datagram socket to `host:port` (port 0 picks a free one).
pub extern "C" fn codira_net_udp_bind(host_addr: usize, host_len: usize, port: u32) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(host) = (unsafe { text(host_addr, host_len) }) else {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    };
    let addrs = match resolve(host, port) {
        Ok(addrs) => addrs,
        Err(code) => return i64::from(code),
    };
    match blocking_io(|| UdpSocket::bind(&addrs[..])) {
        Ok(socket) => register(Socket::Udp(socket)),
        Err(error) => i64::from(error_code(&error)),
    }
}

/// Sends one datagram of `len` bytes to `host:port`. Returns the bytes sent
/// or a negative error.
pub extern "C" fn codira_net_udp_send_to(
    handle: i64,
    host_addr: usize,
    host_len: usize,
    port: u32,
    buf_addr: usize,
    len: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(host) = (unsafe { text(host_addr, host_len) }) else {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    };
    if !check_buffer(buf_addr, len) {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    }
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return i64::from(code),
    };
    let Socket::Udp(udp) = &*socket else {
        return i64::from(refuse(NET_ERR_WRONG_KIND));
    };
    let addrs = match resolve(host, port) {
        Ok(addrs) => addrs,
        Err(code) => return i64::from(code),
    };
    let buf: &[u8] = if len == 0 {
        &[]
    } else {
        // Safety: the program passes `len` readable bytes it keeps alive.
        unsafe { std::slice::from_raw_parts(buf_addr as *const u8, len) }
    };
    match blocking_io(|| udp.send_to(buf, addrs[0])) {
        Ok(n) => n as i64,
        Err(error) => i64::from(error_code(&error)),
    }
}

/// Receives one datagram into `buf_addr..buf_addr + cap` (a longer datagram is
/// cut). Returns its length; the sender's address as `host:port` text goes to
/// `from_addr..from_addr + from_cap`, its length to the `i64` at
/// `from_len_addr` (either may be 0 to ignore the sender; on Windows the
/// length is 0 when the datagram was cut).
pub extern "C" fn codira_net_udp_recv_from(
    handle: i64,
    buf_addr: usize,
    cap: usize,
    from_addr: usize,
    from_cap: usize,
    from_len_addr: usize,
) -> i64 {
    if !check_buffer(buf_addr, cap) {
        return i64::from(refuse(NET_ERR_INVALID_ARGUMENT));
    }
    let socket = match socket_for(handle) {
        Ok(socket) => socket,
        Err(code) => return i64::from(code),
    };
    let Socket::Udp(udp) = &*socket else {
        return i64::from(refuse(NET_ERR_WRONG_KIND));
    };
    let mut scratch = [0u8; 1];
    let buf: &mut [u8] = if cap == 0 {
        &mut scratch[..0]
    } else {
        // Safety: the program passes `cap` writable bytes it keeps alive.
        unsafe { std::slice::from_raw_parts_mut(buf_addr as *mut u8, cap) }
    };
    match blocking_io(|| udp.recv_from(&mut *buf)) {
        Ok((n, from)) => {
            let n_from = give(&from.to_string(), from_addr, from_cap);
            if from_len_addr != 0 {
                // Safety: the program passes a writable `i64`.
                unsafe { (from_len_addr as *mut i64).write_unaligned(n_from.to_le()) };
            }
            n as i64
        }
        // Windows fills the buffer with the start of a datagram longer than
        // it and then fails the call (`WSAEMSGSIZE`); elsewhere the datagram
        // is cut silently. The result is the same: the buffer's worth. The
        // sender's address is not known then.
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(10040) => {
            if from_len_addr != 0 {
                // Safety: the program passes a writable `i64`.
                unsafe { (from_len_addr as *mut i64).write_unaligned(0) };
            }
            cap as i64
        }
        Err(error) => i64::from(error_code(&error)),
    }
}

/// A second handle on the TCP stream of the connection `handle`, for the TLS
/// layer (`native_tls`): both refer to the same socket, so a timeout set on
/// one applies to the other, and closing the connection ends both. A negative
/// `NET_ERR_*` code when `handle` is not a connection.
pub(crate) fn clone_stream(handle: i64) -> Result<TcpStream, i32> {
    let socket = socket_for(handle)?;
    let Socket::Stream(stream) = &*socket else {
        return Err(refuse(NET_ERR_WRONG_KIND));
    };
    stream.try_clone().map_err(|error| error_code(&error))
}

/// Closes a socket of any kind. A call blocked on it in another task returns
/// (the socket is shut down first). Returns `0` or `NET_ERR_BAD_HANDLE`.
pub extern "C" fn codira_net_close(handle: i64) -> i32 {
    let Some(socket) = SOCKETS.lock().remove(handle) else {
        return refuse(NET_ERR_BAD_HANDLE);
    };
    match &*socket {
        Socket::Stream(s) => {
            let _ = s.shutdown(Shutdown::Both);
        }
        Socket::Listener(l) => wake_listener(l),
        Socket::Udp(_) => {}
    }
    0
}

/// A thread blocked in `accept` on a listener returns only when a connection
/// arrives or the descriptor is shut down. On Linux `shutdown(2)` on a
/// listening socket wakes it; macOS and the BSDs refuse that (`ENOTCONN`) and
/// leave the call blocked, so there, as on Windows, connecting to ourselves
/// wakes it, and `codira_net_tcp_accept` drops that connection.
fn wake_listener(listener: &TcpListener) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        // Safety: `shutdown(2)` on a descriptor we own.
        unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        if let Ok(mut addr) = listener.local_addr() {
            if addr.ip().is_unspecified() {
                addr.set_ip(if addr.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                });
            }
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
        }
    }
}

/// The raw OS error number of this thread's last failed network call, or `0`
/// if the runtime refused the call itself.
pub extern "C" fn codira_net_last_os_error() -> i32 {
    with_last_os_error(Cell::get)
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_net_tcp_connect as extern "C" fn(usize, usize, u32, i64) -> i64,
            "codira_net_tcp_connect",
        ),
        IntoFunctionDefinition::into(
            codira_net_tcp_listen as extern "C" fn(usize, usize, u32) -> i64,
            "codira_net_tcp_listen",
        ),
        IntoFunctionDefinition::into(
            codira_net_tcp_accept as extern "C" fn(i64) -> i64,
            "codira_net_tcp_accept",
        ),
        IntoFunctionDefinition::into(
            codira_net_read as extern "C" fn(i64, usize, usize) -> i64,
            "codira_net_read",
        ),
        IntoFunctionDefinition::into(
            codira_net_write as extern "C" fn(i64, usize, usize) -> i64,
            "codira_net_write",
        ),
        IntoFunctionDefinition::into(
            codira_net_shutdown as extern "C" fn(i64, u32) -> i32,
            "codira_net_shutdown",
        ),
        IntoFunctionDefinition::into(
            codira_net_set_timeout as extern "C" fn(i64, i64, i64) -> i32,
            "codira_net_set_timeout",
        ),
        IntoFunctionDefinition::into(
            codira_net_set_nodelay as extern "C" fn(i64, u32) -> i32,
            "codira_net_set_nodelay",
        ),
        IntoFunctionDefinition::into(
            codira_net_local_port as extern "C" fn(i64) -> i64,
            "codira_net_local_port",
        ),
        IntoFunctionDefinition::into(
            codira_net_local_addr as extern "C" fn(i64, usize, usize) -> i64,
            "codira_net_local_addr",
        ),
        IntoFunctionDefinition::into(
            codira_net_peer_addr as extern "C" fn(i64, usize, usize) -> i64,
            "codira_net_peer_addr",
        ),
        IntoFunctionDefinition::into(
            codira_net_udp_bind as extern "C" fn(usize, usize, u32) -> i64,
            "codira_net_udp_bind",
        ),
        IntoFunctionDefinition::into(
            codira_net_udp_send_to as extern "C" fn(i64, usize, usize, u32, usize, usize) -> i64,
            "codira_net_udp_send_to",
        ),
        IntoFunctionDefinition::into(
            codira_net_udp_recv_from
                as extern "C" fn(i64, usize, usize, usize, usize, usize) -> i64,
            "codira_net_udp_recv_from",
        ),
        IntoFunctionDefinition::into(
            codira_net_close as extern "C" fn(i64) -> i32,
            "codira_net_close",
        ),
        IntoFunctionDefinition::into(
            codira_net_last_os_error as extern "C" fn() -> i32,
            "codira_net_last_os_error",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: &str = "127.0.0.1";

    fn host(text: &str) -> (usize, usize) {
        (text.as_ptr() as usize, text.len())
    }

    fn listen() -> (i64, u32) {
        let (a, l) = host(LOOPBACK);
        let listener = codira_net_tcp_listen(a, l, 0);
        assert!(listener > 0, "{listener}");
        (listener, codira_net_local_port(listener) as u32)
    }

    fn connect(port: u32) -> i64 {
        let (a, l) = host(LOOPBACK);
        let handle = codira_net_tcp_connect(a, l, port, 2000);
        assert!(handle > 0, "{handle}");
        handle
    }

    fn write_all(handle: i64, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let n = codira_net_write(handle, data[done..].as_ptr() as usize, data.len() - done);
            assert!(n > 0, "write: {n}");
            done += n as usize;
        }
    }

    fn read_to_end(handle: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = codira_net_read(handle, buf.as_mut_ptr() as usize, buf.len());
            assert!(n >= 0, "read: {n}");
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }

    #[test]
    fn tcp_echoes_and_reports_end_of_file() {
        let (listener, port) = listen();
        let server = std::thread::spawn(move || {
            let conn = codira_net_tcp_accept(listener);
            assert!(conn > 0);
            let data = read_to_end(conn);
            write_all(conn, &data);
            assert_eq!(codira_net_shutdown(conn, NET_SHUT_WRITE), 0);
            assert_eq!(codira_net_close(conn), 0);
        });
        let client = connect(port);
        assert_eq!(codira_net_set_nodelay(client, 1), 0);
        // Addresses, while the connection is up (a closed one has no peer).
        let mut buf = [0u8; 64];
        let n = codira_net_peer_addr(client, buf.as_mut_ptr() as usize, buf.len());
        assert_eq!(
            std::str::from_utf8(&buf[..n as usize]).unwrap(),
            format!("127.0.0.1:{port}")
        );
        // More than one socket buffer, so the server's echo and the client's
        // write overlap: the client writes from a thread while reading here.
        let payload: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let sender = {
            let payload = payload.clone();
            std::thread::spawn(move || {
                write_all(client, &payload);
                assert_eq!(codira_net_shutdown(client, NET_SHUT_WRITE), 0);
            })
        };
        let echoed = read_to_end(client);
        sender.join().unwrap();
        server.join().unwrap();
        assert_eq!(echoed.len(), payload.len());
        assert!(echoed == payload);
        assert_eq!(codira_net_close(client), 0);
        assert_eq!(codira_net_close(client), NET_ERR_BAD_HANDLE);
        assert_eq!(codira_net_close(listener), 0);
    }

    #[test]
    fn errors_are_distinguished() {
        // Nothing listens on a port that was just freed.
        let (listener, port) = listen();
        assert_eq!(codira_net_close(listener), 0);
        let (a, l) = host(LOOPBACK);
        // Windows retries a refused connection for about two seconds before
        // it reports it; the limit is above that.
        assert_eq!(
            codira_net_tcp_connect(a, l, port, 10_000),
            i64::from(NET_ERR_REFUSED)
        );
        // The address is taken.
        let (first, taken) = listen();
        assert_eq!(
            codira_net_tcp_listen(a, l, taken),
            i64::from(NET_ERR_ADDRESS_IN_USE)
        );
        // A name that cannot resolve.
        let (na, nl) = host("no-such-host.invalid");
        assert_eq!(
            codira_net_tcp_connect(na, nl, 80, 2000),
            i64::from(NET_ERR_RESOLVE)
        );
        // Bad arguments.
        assert_eq!(
            codira_net_tcp_connect(a, l, 70000, 0),
            i64::from(NET_ERR_INVALID_ARGUMENT)
        );
        assert_eq!(
            codira_net_tcp_connect(0, 0, 80, 0),
            i64::from(NET_ERR_INVALID_ARGUMENT)
        );
        // The wrong kind of handle, and a stale one.
        let mut buf = [0u8; 8];
        assert_eq!(
            codira_net_read(first, buf.as_mut_ptr() as usize, 8),
            i64::from(NET_ERR_WRONG_KIND)
        );
        assert_eq!(
            codira_net_tcp_accept(0x1234_5678),
            i64::from(NET_ERR_BAD_HANDLE)
        );
        let client = connect(taken);
        assert_eq!(codira_net_tcp_accept(client), i64::from(NET_ERR_WRONG_KIND));
        // A read timeout.
        let conn = codira_net_tcp_accept(first);
        assert!(conn > 0);
        assert_eq!(codira_net_set_timeout(client, 100, 0), 0);
        let start = std::time::Instant::now();
        assert_eq!(
            codira_net_read(client, buf.as_mut_ptr() as usize, 8),
            i64::from(NET_ERR_TIMED_OUT)
        );
        assert!(start.elapsed() >= Duration::from_millis(90));
        // The peer closing is end-of-file, and writing after the peer is gone
        // eventually fails.
        assert_eq!(codira_net_close(conn), 0);
        assert_eq!(codira_net_read(client, buf.as_mut_ptr() as usize, 8), 0);
        let mut failed = false;
        for _ in 0..100 {
            if codira_net_write(client, buf.as_ptr() as usize, 8) < 0 {
                failed = true;
                break;
            }
        }
        assert!(failed);
        codira_net_close(client);
        codira_net_close(first);
    }

    #[test]
    fn closing_a_listener_wakes_a_blocked_accept() {
        let (listener, _) = listen();
        let waiter = std::thread::spawn(move || codira_net_tcp_accept(listener));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(codira_net_close(listener), 0);
        let result = waiter.join().unwrap();
        assert!(result < 0, "{result}");
    }

    #[test]
    fn udp_sends_and_receives_datagrams() {
        let (a, l) = host(LOOPBACK);
        let one = codira_net_udp_bind(a, l, 0);
        let two = codira_net_udp_bind(a, l, 0);
        assert!(one > 0 && two > 0);
        let (p1, p2) = (
            codira_net_local_port(one) as u32,
            codira_net_local_port(two) as u32,
        );
        let message = b"datagram";
        assert_eq!(
            codira_net_udp_send_to(one, a, l, p2, message.as_ptr() as usize, message.len()),
            message.len() as i64
        );
        let mut buf = [0u8; 64];
        let mut from = [0u8; 64];
        let mut from_len = 0i64;
        assert_eq!(codira_net_set_timeout(two, 2000, 0), 0);
        let n = codira_net_udp_recv_from(
            two,
            buf.as_mut_ptr() as usize,
            buf.len(),
            from.as_mut_ptr() as usize,
            from.len(),
            &mut from_len as *mut i64 as usize,
        );
        assert_eq!(&buf[..n as usize], message);
        assert_eq!(
            std::str::from_utf8(&from[..from_len as usize]).unwrap(),
            format!("127.0.0.1:{p1}")
        );
        // A datagram longer than the buffer is cut, and nothing waiting times
        // out.
        let long = [7u8; 100];
        codira_net_udp_send_to(one, a, l, p2, long.as_ptr() as usize, long.len());
        let n = codira_net_udp_recv_from(two, buf.as_mut_ptr() as usize, 10, 0, 0, 0);
        assert_eq!(n, 10);
        assert_eq!(codira_net_set_timeout(two, 100, 0), 0);
        assert_eq!(
            codira_net_udp_recv_from(two, buf.as_mut_ptr() as usize, 10, 0, 0, 0),
            i64::from(NET_ERR_TIMED_OUT)
        );
        assert_eq!(codira_net_tcp_accept(one), i64::from(NET_ERR_WRONG_KIND));
        codira_net_close(one);
        codira_net_close(two);
    }
}
