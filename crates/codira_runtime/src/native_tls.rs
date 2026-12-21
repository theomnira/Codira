//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The TLS services of `std/net/tls.code`: a client or server configuration
//!   (trust anchors, a certificate and key), and TLS 1.2 and 1.3 over a TCP
//!   connection of `native_net`: connect, accept, read, write, shut down,
//!   close, the protocol negotiated by ALPN, and the version.
//!
//! No protocol or cryptography is written here. It is the `rustls` crate with
//! the `ring` provider (no C library to build beyond ring's own), whose
//! certificate checking is `rustls-webpki`. Trust anchors come from the
//! platform's certificate store (`rustls-native-certs`), falling back to the
//! Mozilla roots bundled in `webpki-roots` when the platform has none (a
//! minimal container), plus any anchors the program passes as PEM: an
//! internal CA is trusted by *adding* it, never by turning verification off.
//! There is no function here, and none in std, that skips verification.
//!
//! **Verification.** A client always verifies the server's certificate chain
//! against the anchors, its validity period, and that it is for the name the
//! program asked for (a DNS name, or an IP address). A failure is
//! `TLS_ERR_CERTIFICATE`, and `codira_tls_last_error` says which. A peer that
//! closes the connection without a `close_notify` is `TLS_ERR_TRUNCATED`, not
//! end-of-file, so an attacker cannot cut a message short unnoticed.
//!
//! **Blocking and tasks.** The handshake, reads and writes wait on the
//! network, so each runs through `tasks::blocking_io` as the socket services
//! do. A session holds one lock while it does so: one task may use it at a
//! time (an HTTP exchange does). Timeouts are the socket's: set them with
//! `codira_net_set_timeout` on the connection.
//!
//! **Ownership.** A session uses its own handle on the connection's stream
//! (`native_net::clone_stream`); the program still closes the connection with
//! `codira_net_close`, and closes the session first (`codira_tls_close`).

use std::{
    cell::RefCell,
    io::{self, Read, Write},
    net::TcpStream,
    sync::Arc,
};

use parking_lot::Mutex;
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName},
    ClientConfig, ClientConnection, CommonState, RootCertStore, ServerConfig, ServerConnection,
    StreamOwned,
};

use crate::{
    native_handles::HandleTable, native_net::clone_stream, tasks::blocking_io, FunctionDefinition,
    IntoFunctionDefinition,
};

/// An address, length or option was refused.
pub const TLS_ERR_INVALID_ARGUMENT: i32 = -1;
/// The handle is not a live configuration or session.
pub const TLS_ERR_BAD_HANDLE: i32 = -2;
/// The PEM text, certificate or key could not be used.
pub const TLS_ERR_CONFIG: i32 = -3;
/// The peer's certificate was rejected (unknown issuer, expired, wrong name..).
pub const TLS_ERR_CERTIFICATE: i32 = -4;
/// The handshake failed for another reason (no common protocol or cipher, a
/// bad message, an alert from the peer).
pub const TLS_ERR_HANDSHAKE: i32 = -5;
/// The peer closed the connection without a `close_notify`.
pub const TLS_ERR_TRUNCATED: i32 = -6;
/// A read or write timed out.
pub const TLS_ERR_TIMED_OUT: i32 = -7;
/// A network error under the session.
pub const TLS_ERR_IO: i32 = -8;
/// The session has been shut down for writing.
pub const TLS_ERR_CLOSED: i32 = -9;
/// The table is full, or the handle is not a connection.
pub const TLS_ERR_LIMIT: i32 = -10;
/// A protocol error after the handshake (a bad record).
pub const TLS_ERR_PROTOCOL: i32 = -11;

/// `codira_tls_client_config` mode: the platform's roots (the bundled ones if
/// it has none), plus the program's.
pub const TLS_ROOTS_DEFAULT: u32 = 0;
/// `codira_tls_client_config` mode: only the anchors the program passes.
pub const TLS_ROOTS_ONLY_GIVEN: u32 = 1;

enum Config {
    Client(Arc<ClientConfig>),
    Server(Arc<ServerConfig>),
}

/// A TLS connection of either side over a TCP stream.
enum Conn {
    Client(StreamOwned<ClientConnection, TcpStream>),
    Server(StreamOwned<ServerConnection, TcpStream>),
}

impl Conn {
    fn common(&self) -> &CommonState {
        match self {
            Conn::Client(s) => &s.conn,
            Conn::Server(s) => &s.conn,
        }
    }

    fn send_close_notify(&mut self) {
        match self {
            Conn::Client(s) => s.conn.send_close_notify(),
            Conn::Server(s) => s.conn.send_close_notify(),
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Client(s) => s.read(buf),
            Conn::Server(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Client(s) => s.write(buf),
            Conn::Server(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Client(s) => s.flush(),
            Conn::Server(s) => s.flush(),
        }
    }
}

struct Session {
    io: Mutex<Conn>,
}

static CONFIGS: Mutex<HandleTable<Arc<Config>>> = Mutex::new(HandleTable::new(9));
static SESSIONS: Mutex<HandleTable<Arc<Session>>> = Mutex::new(HandleTable::new(10));

thread_local! {
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

// Accessed only through accessors that are never inlined: a task on a
// fiber may suspend between two accesses and resume on another thread, and
// an inlined access could reuse the previous thread's address (see
// `tasks::fiber`).
#[inline(never)]
fn with_last_error<R>(f: impl FnOnce(&RefCell<String>) -> R) -> R {
    LAST_ERROR.with(f)
}

/// Exchanges the thread's last error with `state`: a switch to or from a
/// fiber (`tasks::fiber`), whose error is its own.
pub(crate) fn swap_fiber_last_error(state: &mut String) {
    with_last_error(|last| std::mem::swap(&mut *last.borrow_mut(), state));
}

fn note(message: impl std::fmt::Display) {
    with_last_error(|last| *last.borrow_mut() = message.to_string());
}

fn refuse(code: i32, message: &str) -> i32 {
    note(message);
    code
}

/// # Safety
///
/// When the checks pass the range must be readable.
unsafe fn bytes<'a>(addr: usize, len: usize) -> Option<&'a [u8]> {
    if len > 16 * 1024 * 1024 || (addr == 0 && len != 0) {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    // Safety: the caller's contract.
    Some(unsafe { std::slice::from_raw_parts(addr as *const u8, len) })
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // rustls marks the ring provider deprecated because it has no post-quantum
    // key exchange (that needs aws-lc-rs, a C library); this runtime chose ring
    // on purpose, and says so in its documentation.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

fn alpn_list(text: &[u8]) -> Vec<Vec<u8>> {
    text.split(|b| *b == b',')
        .map(|p| {
            p.iter()
                .copied()
                .filter(|b| *b != b' ')
                .collect::<Vec<u8>>()
        })
        .filter(|p| !p.is_empty())
        .collect()
}

/// The trust anchors of the platform's certificate store, or the bundled
/// Mozilla roots if it has none.
fn default_roots() -> RootCertStore {
    let mut store = RootCertStore::empty();
    let loaded = rustls_native_certs::load_native_certs();
    let (added, _ignored) = store.add_parsable_certificates(loaded.certs);
    if added == 0 {
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    store
}

/// Makes a client configuration: trust anchors (`mode`; `extra_pem`, the PEM
/// certificates to trust as well, may be empty) and the ALPN protocols to
/// offer (comma separated, e.g. `http/1.1`; empty for none). Returns a
/// configuration handle or a negative error. Never skips verification.
pub extern "C" fn codira_tls_client_config(
    mode: u32,
    extra_addr: usize,
    extra_len: usize,
    alpn_addr: usize,
    alpn_len: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(extra), Some(alpn)) = (unsafe { bytes(extra_addr, extra_len) }, unsafe {
        bytes(alpn_addr, alpn_len)
    }) else {
        return i64::from(refuse(TLS_ERR_INVALID_ARGUMENT, "bad address or length"));
    };
    if mode > TLS_ROOTS_ONLY_GIVEN {
        return i64::from(refuse(TLS_ERR_INVALID_ARGUMENT, "unknown roots mode"));
    }
    let mut roots = if mode == TLS_ROOTS_ONLY_GIVEN {
        RootCertStore::empty()
    } else {
        default_roots()
    };
    let mut given = 0;
    for cert in CertificateDer::pem_slice_iter(extra) {
        let Ok(cert) = cert else {
            return i64::from(refuse(
                TLS_ERR_CONFIG,
                "the extra trust anchors are not valid PEM",
            ));
        };
        if let Err(error) = roots.add(cert) {
            return i64::from(refuse(
                TLS_ERR_CONFIG,
                &format!("an extra trust anchor was rejected: {error}"),
            ));
        }
        given += 1;
    }
    if roots.is_empty() || (mode == TLS_ROOTS_ONLY_GIVEN && given == 0) {
        return i64::from(refuse(
            TLS_ERR_CONFIG,
            "no trust anchors: every server would be refused",
        ));
    }
    let builder = match ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
    {
        Ok(builder) => builder,
        Err(error) => return i64::from(refuse(TLS_ERR_CONFIG, &error.to_string())),
    };
    let mut config = builder.with_root_certificates(roots).with_no_client_auth();
    config.alpn_protocols = alpn_list(alpn);
    match CONFIGS
        .lock()
        .insert(Arc::new(Config::Client(Arc::new(config))))
    {
        Ok(handle) => handle,
        Err(_) => i64::from(refuse(TLS_ERR_LIMIT, "too many configurations")),
    }
}

/// Makes a server configuration from a PEM certificate chain (the server's
/// certificate first) and a PEM private key (PKCS#8, PKCS#1 or SEC1), and the
/// ALPN protocols it accepts. No client certificate is asked for.
pub extern "C" fn codira_tls_server_config(
    cert_addr: usize,
    cert_len: usize,
    key_addr: usize,
    key_len: usize,
    alpn_addr: usize,
    alpn_len: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(cert), Some(key), Some(alpn)) = (
        unsafe { bytes(cert_addr, cert_len) },
        unsafe { bytes(key_addr, key_len) },
        unsafe { bytes(alpn_addr, alpn_len) },
    ) else {
        return i64::from(refuse(TLS_ERR_INVALID_ARGUMENT, "bad address or length"));
    };
    let chain: Result<Vec<CertificateDer<'static>>, _> =
        CertificateDer::pem_slice_iter(cert).collect();
    let Ok(chain) = chain else {
        return i64::from(refuse(TLS_ERR_CONFIG, "the certificate is not valid PEM"));
    };
    if chain.is_empty() {
        return i64::from(refuse(TLS_ERR_CONFIG, "no certificate in the PEM text"));
    }
    let Ok(key) = PrivateKeyDer::from_pem_slice(key) else {
        return i64::from(refuse(TLS_ERR_CONFIG, "no private key in the PEM text"));
    };
    let builder = match ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
    {
        Ok(builder) => builder,
        Err(error) => return i64::from(refuse(TLS_ERR_CONFIG, &error.to_string())),
    };
    let mut config = match builder.with_no_client_auth().with_single_cert(chain, key) {
        Ok(config) => config,
        Err(error) => {
            return i64::from(refuse(
                TLS_ERR_CONFIG,
                &format!("the certificate and key cannot be used: {error}"),
            ))
        }
    };
    config.alpn_protocols = alpn_list(alpn);
    match CONFIGS
        .lock()
        .insert(Arc::new(Config::Server(Arc::new(config))))
    {
        Ok(handle) => handle,
        Err(_) => i64::from(refuse(TLS_ERR_LIMIT, "too many configurations")),
    }
}

/// Releases a configuration. Sessions made from it keep working.
pub extern "C" fn codira_tls_free_config(config: i64) -> i32 {
    if CONFIGS.lock().remove(config).is_some() {
        0
    } else {
        refuse(TLS_ERR_BAD_HANDLE, "not a configuration")
    }
}

/// The error code and message for an I/O error from a session.
fn classify(error: &io::Error, handshaking: bool) -> i32 {
    if let Some(inner) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    {
        note(inner);
        return match inner {
            rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented => {
                TLS_ERR_CERTIFICATE
            }
            _ if handshaking => TLS_ERR_HANDSHAKE,
            rustls::Error::AlertReceived(_) => TLS_ERR_HANDSHAKE,
            _ => TLS_ERR_PROTOCOL,
        };
    }
    note(error);
    match error.kind() {
        io::ErrorKind::UnexpectedEof => TLS_ERR_TRUNCATED,
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => TLS_ERR_TIMED_OUT,
        io::ErrorKind::BrokenPipe => TLS_ERR_CLOSED,
        _ if handshaking => TLS_ERR_HANDSHAKE,
        _ => TLS_ERR_IO,
    }
}

fn register(conn: Conn) -> i64 {
    let session = Arc::new(Session {
        io: Mutex::new(conn),
    });
    match SESSIONS.lock().insert(session) {
        Ok(handle) => handle,
        Err(_) => i64::from(refuse(TLS_ERR_LIMIT, "too many sessions")),
    }
}

/// Runs the handshake to its end.
fn handshake(conn: &mut Conn) -> Result<(), i32> {
    match conn {
        Conn::Client(s) => {
            while s.conn.is_handshaking() {
                if let Err(error) = s.conn.complete_io(&mut s.sock) {
                    return Err(classify(&error, true));
                }
            }
        }
        Conn::Server(s) => {
            while s.conn.is_handshaking() {
                if let Err(error) = s.conn.complete_io(&mut s.sock) {
                    return Err(classify(&error, true));
                }
            }
        }
    }
    Ok(())
}

/// Starts TLS as a client on the connection `socket` (a handle of
/// `codira_net_tcp_connect`), for the server called `name` (a DNS name or an IP
/// address: the certificate must be for it), and runs the handshake. Returns
/// a session handle or a negative error (`TLS_ERR_CERTIFICATE` when the
/// server's certificate is not acceptable).
pub extern "C" fn codira_tls_connect(
    socket: i64,
    config: i64,
    name_addr: usize,
    name_len: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) =
        (unsafe { bytes(name_addr, name_len) }).and_then(|b| std::str::from_utf8(b).ok())
    else {
        return i64::from(refuse(
            TLS_ERR_INVALID_ARGUMENT,
            "the server name is not text",
        ));
    };
    let config = CONFIGS.lock().get(config).cloned();
    let Some(Config::Client(client)) = config.as_deref() else {
        return i64::from(refuse(TLS_ERR_BAD_HANDLE, "not a client configuration"));
    };
    let client = Arc::clone(client);
    let Ok(server_name) = ServerName::try_from(name.to_owned()) else {
        return i64::from(refuse(TLS_ERR_INVALID_ARGUMENT, "not a valid server name"));
    };
    let stream = match clone_stream(socket) {
        Ok(stream) => stream,
        Err(code) => {
            return i64::from(refuse(TLS_ERR_LIMIT, &format!("not a connection ({code})")))
        }
    };
    let mut conn = match ClientConnection::new(client, server_name) {
        Ok(conn) => Conn::Client(StreamOwned::new(conn, stream)),
        Err(error) => return i64::from(refuse(TLS_ERR_HANDSHAKE, &error.to_string())),
    };
    match blocking_io(|| handshake(&mut conn)) {
        Ok(()) => register(conn),
        Err(code) => i64::from(code),
    }
}

/// Starts TLS as a server on the connection `socket` (from
/// `codira_net_tcp_accept`) and runs the handshake.
pub extern "C" fn codira_tls_accept(socket: i64, config: i64) -> i64 {
    let config = CONFIGS.lock().get(config).cloned();
    let Some(Config::Server(server)) = config.as_deref() else {
        return i64::from(refuse(TLS_ERR_BAD_HANDLE, "not a server configuration"));
    };
    let server = Arc::clone(server);
    let stream = match clone_stream(socket) {
        Ok(stream) => stream,
        Err(code) => {
            return i64::from(refuse(TLS_ERR_LIMIT, &format!("not a connection ({code})")))
        }
    };
    let mut conn = match ServerConnection::new(server) {
        Ok(conn) => Conn::Server(StreamOwned::new(conn, stream)),
        Err(error) => return i64::from(refuse(TLS_ERR_HANDSHAKE, &error.to_string())),
    };
    match blocking_io(|| handshake(&mut conn)) {
        Ok(()) => register(conn),
        Err(code) => i64::from(code),
    }
}

fn session_for(handle: i64) -> Result<Arc<Session>, i32> {
    SESSIONS
        .lock()
        .get(handle)
        .cloned()
        .ok_or_else(|| refuse(TLS_ERR_BAD_HANDLE, "not a session"))
}

/// Reads decrypted bytes: the count, `0` after the peer's `close_notify` (a
/// clean end), or a negative error (`TLS_ERR_TRUNCATED` when the peer closed
/// without one).
pub extern "C" fn codira_tls_read(session: i64, buf_addr: usize, len: usize) -> i64 {
    let session = match session_for(session) {
        Ok(session) => session,
        Err(code) => return i64::from(code),
    };
    if len == 0 {
        return 0;
    }
    if buf_addr == 0 || isize::try_from(len).is_err() {
        return i64::from(refuse(TLS_ERR_INVALID_ARGUMENT, "bad buffer"));
    }
    // Safety: the program passes `len` writable bytes it keeps alive.
    let buf = unsafe { std::slice::from_raw_parts_mut(buf_addr as *mut u8, len) };
    let result = blocking_io(|| session.io.lock().read(buf));
    match result {
        Ok(n) => n as i64,
        Err(error) => i64::from(classify(&error, false)),
    }
}

/// Encrypts and sends bytes: the count written, which may be fewer than
/// `len`, or a negative error.
pub extern "C" fn codira_tls_write(session: i64, buf_addr: usize, len: usize) -> i64 {
    let session = match session_for(session) {
        Ok(session) => session,
        Err(code) => return i64::from(code),
    };
    if len == 0 {
        return 0;
    }
    if buf_addr == 0 || isize::try_from(len).is_err() {
        return i64::from(refuse(TLS_ERR_INVALID_ARGUMENT, "bad buffer"));
    }
    // Safety: the program passes `len` readable bytes it keeps alive.
    let buf = unsafe { std::slice::from_raw_parts(buf_addr as *const u8, len) };
    let result = blocking_io(|| {
        let mut io = session.io.lock();
        let n = io.write(buf)?;
        io.flush()?;
        Ok::<usize, io::Error>(n)
    });
    match result {
        Ok(n) => n as i64,
        Err(error) => i64::from(classify(&error, false)),
    }
}

/// Sends `close_notify`: this side will write no more. The peer can still be
/// read until it does the same. Returns `0` or a negative error.
pub extern "C" fn codira_tls_shutdown(session: i64) -> i32 {
    let session = match session_for(session) {
        Ok(session) => session,
        Err(code) => return code,
    };
    let result = blocking_io(|| {
        let mut io = session.io.lock();
        io.send_close_notify();
        io.flush()
    });
    match result {
        Ok(()) => 0,
        Err(error) => classify(&error, false),
    }
}

/// The protocol negotiated by ALPN (`http/1.1`): its length, copied (cut at
/// `cap`) to `buf_addr`; `0` when none was agreed.
pub extern "C" fn codira_tls_alpn(session: i64, buf_addr: usize, cap: usize) -> i64 {
    let session = match session_for(session) {
        Ok(session) => session,
        Err(code) => return i64::from(code),
    };
    let io = session.io.lock();
    let Some(protocol) = io.common().alpn_protocol() else {
        return 0;
    };
    if buf_addr != 0 && cap != 0 {
        let n = protocol.len().min(cap);
        // Safety: the program passes `cap` writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(protocol.as_ptr(), buf_addr as *mut u8, n) };
    }
    protocol.len() as i64
}

/// The protocol version: 772 for TLS 1.3 (0x0304), 771 for TLS 1.2 (0x0303).
pub extern "C" fn codira_tls_version(session: i64) -> i64 {
    let session = match session_for(session) {
        Ok(session) => session,
        Err(code) => return i64::from(code),
    };
    let io = session.io.lock();
    match io.common().protocol_version() {
        Some(version) => i64::from(u16::from(version)),
        None => 0,
    }
}

/// Releases a session (the connection under it is closed with
/// `codira_net_close`). Call `codira_tls_shutdown` first to say goodbye.
pub extern "C" fn codira_tls_close(session: i64) -> i32 {
    if SESSIONS.lock().remove(session).is_some() {
        0
    } else {
        refuse(TLS_ERR_BAD_HANDLE, "not a session")
    }
}

/// What went wrong in this thread's last failed TLS call, as text: its length,
/// copied (cut at `cap`) to `buf_addr`.
pub extern "C" fn codira_tls_last_error(buf_addr: usize, cap: usize) -> i64 {
    with_last_error(|last| {
        let text = last.borrow();
        if buf_addr != 0 && cap != 0 {
            let n = text.len().min(cap);
            // Safety: the program passes `cap` writable bytes.
            unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), buf_addr as *mut u8, n) };
        }
        text.len() as i64
    })
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_tls_client_config as extern "C" fn(u32, usize, usize, usize, usize) -> i64,
            "codira_tls_client_config",
        ),
        IntoFunctionDefinition::into(
            codira_tls_server_config
                as extern "C" fn(usize, usize, usize, usize, usize, usize) -> i64,
            "codira_tls_server_config",
        ),
        IntoFunctionDefinition::into(
            codira_tls_free_config as extern "C" fn(i64) -> i32,
            "codira_tls_free_config",
        ),
        IntoFunctionDefinition::into(
            codira_tls_connect as extern "C" fn(i64, i64, usize, usize) -> i64,
            "codira_tls_connect",
        ),
        IntoFunctionDefinition::into(
            codira_tls_accept as extern "C" fn(i64, i64) -> i64,
            "codira_tls_accept",
        ),
        IntoFunctionDefinition::into(
            codira_tls_read as extern "C" fn(i64, usize, usize) -> i64,
            "codira_tls_read",
        ),
        IntoFunctionDefinition::into(
            codira_tls_write as extern "C" fn(i64, usize, usize) -> i64,
            "codira_tls_write",
        ),
        IntoFunctionDefinition::into(
            codira_tls_shutdown as extern "C" fn(i64) -> i32,
            "codira_tls_shutdown",
        ),
        IntoFunctionDefinition::into(
            codira_tls_alpn as extern "C" fn(i64, usize, usize) -> i64,
            "codira_tls_alpn",
        ),
        IntoFunctionDefinition::into(
            codira_tls_version as extern "C" fn(i64) -> i64,
            "codira_tls_version",
        ),
        IntoFunctionDefinition::into(
            codira_tls_close as extern "C" fn(i64) -> i32,
            "codira_tls_close",
        ),
        IntoFunctionDefinition::into(
            codira_tls_last_error as extern "C" fn(usize, usize) -> i64,
            "codira_tls_last_error",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use rcgen::{
        date_time_ymd, BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair,
    };

    use super::*;
    use crate::native_net::{
        codira_net_close, codira_net_local_port, codira_net_read, codira_net_set_timeout,
        codira_net_tcp_accept, codira_net_tcp_connect, codira_net_tcp_listen, codira_net_write,
    };

    /// A certificate authority and what it signs.
    struct Pki {
        ca_pem: String,
        ca_issuer: Issuer<'static, KeyPair>,
    }

    fn pki(name: &str) -> Pki {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        Pki {
            ca_pem: cert.pem(),
            ca_issuer: Issuer::new(params, key),
        }
    }

    /// A certificate for `names` (DNS names and IP addresses), valid between
    /// the given years, signed by the authority; returns (certificate PEM, key
    /// PEM).
    fn leaf(pki: &Pki, names: &[&str], from: i32, to: i32) -> (String, String) {
        let mut params =
            CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .unwrap();
        params.not_before = date_time_ymd(from, 1, 1);
        params.not_after = date_time_ymd(to, 1, 1);
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &pki.ca_issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    fn client_config(mode: u32, extra: &str, alpn: &str) -> i64 {
        let handle = codira_tls_client_config(
            mode,
            extra.as_ptr() as usize,
            extra.len(),
            alpn.as_ptr() as usize,
            alpn.len(),
        );
        assert!(handle > 0, "client config: {handle} {}", last_error());
        handle
    }

    fn server_config(cert: &str, key: &str, alpn: &str) -> i64 {
        let handle = codira_tls_server_config(
            cert.as_ptr() as usize,
            cert.len(),
            key.as_ptr() as usize,
            key.len(),
            alpn.as_ptr() as usize,
            alpn.len(),
        );
        assert!(handle > 0, "server config: {handle} {}", last_error());
        handle
    }

    fn last_error() -> String {
        let mut buf = [0u8; 512];
        let n = codira_tls_last_error(buf.as_mut_ptr() as usize, buf.len());
        String::from_utf8_lossy(&buf[..n as usize]).into_owned()
    }

    /// A TCP listener on a free loopback port.
    fn listen() -> (i64, u32) {
        let host = "127.0.0.1";
        let listener = codira_net_tcp_listen(host.as_ptr() as usize, host.len(), 0);
        assert!(listener > 0);
        (listener, codira_net_local_port(listener) as u32)
    }

    fn tcp_connect(port: u32) -> i64 {
        let host = "127.0.0.1";
        let socket = codira_net_tcp_connect(host.as_ptr() as usize, host.len(), port, 5000);
        assert!(socket > 0);
        assert_eq!(codira_net_set_timeout(socket, 5000, 5000), 0);
        socket
    }

    fn read_all(session: i64) -> Result<Vec<u8>, i64> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = codira_tls_read(session, buf.as_mut_ptr() as usize, buf.len());
            if n < 0 {
                return Err(n);
            }
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }

    fn write_all(session: i64, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let n = codira_tls_write(session, data[done..].as_ptr() as usize, data.len() - done);
            assert!(n > 0, "write: {n} {}", last_error());
            done += n as usize;
        }
    }

    /// Runs a TLS server on `listener` for one connection: it echoes what it
    /// reads until the client's `close_notify`, says goodbye, and reports the
    /// ALPN protocol it agreed.
    fn echo_server(listener: i64, config: i64) -> std::thread::JoinHandle<Result<String, i64>> {
        std::thread::spawn(move || {
            let socket = codira_net_tcp_accept(listener);
            assert!(socket > 0);
            codira_net_set_timeout(socket, 5000, 5000);
            let session = codira_tls_accept(socket, config);
            if session < 0 {
                codira_net_close(socket);
                return Err(session);
            }
            let mut buf = [0u8; 16];
            let n = codira_tls_alpn(session, buf.as_mut_ptr() as usize, buf.len());
            let alpn = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
            let data = read_all(session)?;
            write_all(session, &data);
            assert_eq!(codira_tls_shutdown(session), 0);
            assert_eq!(codira_tls_close(session), 0);
            codira_net_close(socket);
            Ok(alpn)
        })
    }

    #[test]
    fn a_session_with_a_trusted_certificate_carries_data_both_ways() {
        let pki = pki("Test CA");
        let (cert, key) = leaf(&pki, &["localhost", "127.0.0.1"], 2020, 2040);
        let (listener, port) = listen();
        let server = echo_server(listener, server_config(&cert, &key, "h2,http/1.1"));
        let config = client_config(TLS_ROOTS_ONLY_GIVEN, &pki.ca_pem, "http/1.1");
        let socket = tcp_connect(port);
        let session = codira_tls_connect(socket, config, "localhost".as_ptr() as usize, 9);
        assert!(session > 0, "{session}: {}", last_error());
        assert_eq!(
            codira_tls_version(session),
            0x0304,
            "TLS 1.3 is the default"
        );
        let mut buf = [0u8; 16];
        let n = codira_tls_alpn(session, buf.as_mut_ptr() as usize, 16);
        assert_eq!(&buf[..n as usize], b"http/1.1");
        // More than a record's worth, so the data takes several records.
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        write_all(session, &payload);
        assert_eq!(codira_tls_shutdown(session), 0);
        let echoed = read_all(session).unwrap();
        assert!(echoed == payload);
        assert_eq!(codira_tls_close(session), 0);
        assert_eq!(codira_tls_close(session), TLS_ERR_BAD_HANDLE);
        assert_eq!(server.join().unwrap().unwrap(), "http/1.1");
        codira_net_close(socket);
        codira_net_close(listener);
        assert_eq!(codira_tls_free_config(config), 0);
    }

    /// A handshake the client must refuse: returns the code and the message.
    fn refused(
        server_names: &[&str],
        from: i32,
        to: i32,
        client_trusts_given: bool,
        connect_to: &str,
    ) -> (i64, String) {
        let server_pki = pki("Server CA");
        let other_pki = pki("Some Other CA");
        let (cert, key) = leaf(&server_pki, server_names, from, to);
        let (listener, port) = listen();
        let server = echo_server(listener, server_config(&cert, &key, ""));
        let trusted = if client_trusts_given {
            &server_pki.ca_pem
        } else {
            &other_pki.ca_pem
        };
        let config = client_config(TLS_ROOTS_ONLY_GIVEN, trusted, "");
        let socket = tcp_connect(port);
        let session = codira_tls_connect(
            socket,
            config,
            connect_to.as_ptr() as usize,
            connect_to.len(),
        );
        let message = last_error();
        codira_net_close(socket);
        let _ = server.join();
        codira_net_close(listener);
        (session, message)
    }

    #[test]
    fn a_certificate_that_is_not_acceptable_is_refused_with_its_reason() {
        // The authority is not trusted.
        let (code, message) = refused(&["localhost"], 2020, 2040, false, "localhost");
        assert_eq!(code, i64::from(TLS_ERR_CERTIFICATE), "{message}");
        assert!(message.contains("UnknownIssuer"), "{message}");
        // The certificate is for another name.
        let (code, message) = refused(&["other.example"], 2020, 2040, true, "localhost");
        assert_eq!(code, i64::from(TLS_ERR_CERTIFICATE), "{message}");
        assert!(message.contains("not valid for name"), "{message}");
        // The certificate has expired.
        let (code, message) = refused(&["localhost"], 2000, 2001, true, "localhost");
        assert_eq!(code, i64::from(TLS_ERR_CERTIFICATE), "{message}");
        assert!(message.contains("expired"), "{message}");
        // The certificate is not valid yet.
        let (code, message) = refused(&["localhost"], 2090, 2091, true, "localhost");
        assert_eq!(code, i64::from(TLS_ERR_CERTIFICATE), "{message}");
        assert!(message.contains("not valid yet"), "{message}");
    }

    #[test]
    fn an_ip_address_is_checked_against_the_certificates_ip_names() {
        let pki = pki("IP CA");
        let (cert, key) = leaf(&pki, &["127.0.0.1"], 2020, 2040);
        let (listener, port) = listen();
        let server = echo_server(listener, server_config(&cert, &key, ""));
        let config = client_config(TLS_ROOTS_ONLY_GIVEN, &pki.ca_pem, "");
        let socket = tcp_connect(port);
        let session = codira_tls_connect(socket, config, "127.0.0.1".as_ptr() as usize, 9);
        assert!(session > 0, "{session}: {}", last_error());
        assert_eq!(codira_tls_shutdown(session), 0);
        assert_eq!(read_all(session).unwrap(), b"");
        server.join().unwrap().unwrap();
        // The same certificate does not vouch for a DNS name.
        let (listener2, port2) = listen();
        let (cert2, key2) = leaf(&pki, &["127.0.0.1"], 2020, 2040);
        let server2 = echo_server(listener2, server_config(&cert2, &key2, ""));
        let socket2 = tcp_connect(port2);
        let refused = codira_tls_connect(socket2, config, "localhost".as_ptr() as usize, 9);
        assert_eq!(refused, i64::from(TLS_ERR_CERTIFICATE), "{}", last_error());
        let _ = server2.join();
        for h in [socket, socket2, listener, listener2] {
            codira_net_close(h);
        }
    }

    #[test]
    fn a_connection_cut_without_close_notify_is_truncation_not_end_of_file() {
        let pki = pki("Cut CA");
        let (cert, key) = leaf(&pki, &["localhost"], 2020, 2040);
        let (listener, port) = listen();
        let config_s = server_config(&cert, &key, "");
        let server = std::thread::spawn(move || {
            let socket = codira_net_tcp_accept(listener);
            let session = codira_tls_accept(socket, config_s);
            assert!(session > 0);
            write_all(session, b"half a message");
            // Close the TCP connection under the session: no close_notify.
            codira_net_close(socket);
        });
        let config = client_config(TLS_ROOTS_ONLY_GIVEN, &pki.ca_pem, "");
        let socket = tcp_connect(port);
        let session = codira_tls_connect(socket, config, "localhost".as_ptr() as usize, 9);
        assert!(session > 0);
        server.join().unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 64];
        let end = loop {
            let n = codira_tls_read(session, buf.as_mut_ptr() as usize, buf.len());
            if n <= 0 {
                break n;
            }
            got.extend_from_slice(&buf[..n as usize]);
        };
        assert_eq!(got, b"half a message");
        assert_eq!(end, i64::from(TLS_ERR_TRUNCATED), "{}", last_error());
        codira_net_close(socket);
        codira_net_close(listener);
    }

    #[test]
    fn the_default_roots_do_not_trust_a_private_authority() {
        // Platform roots, or the bundled ones, never contain this CA:
        // verification is on by default and nothing here turns it off.
        let pki = pki("Private CA");
        let (cert, key) = leaf(&pki, &["localhost"], 2020, 2040);
        let (listener, port) = listen();
        let server = echo_server(listener, server_config(&cert, &key, ""));
        let config = client_config(TLS_ROOTS_DEFAULT, "", "");
        let socket = tcp_connect(port);
        let session = codira_tls_connect(socket, config, "localhost".as_ptr() as usize, 9);
        assert_eq!(session, i64::from(TLS_ERR_CERTIFICATE), "{}", last_error());
        codira_net_close(socket);
        let _ = server.join();
        // Adding the authority as an extra anchor makes it trusted.
        let server = echo_server(listener, server_config(&cert, &key, ""));
        let config = client_config(TLS_ROOTS_DEFAULT, &pki.ca_pem, "");
        let socket = tcp_connect(port);
        let session = codira_tls_connect(socket, config, "localhost".as_ptr() as usize, 9);
        assert!(session > 0, "{session}: {}", last_error());
        assert_eq!(codira_tls_shutdown(session), 0);
        let _ = read_all(session);
        let _ = server.join();
        codira_net_close(socket);
        codira_net_close(listener);
    }

    #[test]
    fn bad_configuration_is_refused_and_never_weakens_verification() {
        let pem = "not a pem";
        let handle =
            codira_tls_client_config(TLS_ROOTS_ONLY_GIVEN, pem.as_ptr() as usize, pem.len(), 0, 0);
        // Text that is not PEM yields no anchors, and a configuration with none
        // would refuse every server: it is refused, not accepted.
        assert_eq!(handle, i64::from(TLS_ERR_CONFIG), "{}", last_error());
        assert_eq!(
            codira_tls_client_config(TLS_ROOTS_ONLY_GIVEN, 0, 0, 0, 0),
            i64::from(TLS_ERR_CONFIG)
        );
        assert_eq!(
            codira_tls_client_config(7, 0, 0, 0, 0),
            i64::from(TLS_ERR_INVALID_ARGUMENT)
        );
        let pki = pki("Mismatch CA");
        let (cert, _) = leaf(&pki, &["localhost"], 2020, 2040);
        let (_, other_key) = leaf(&pki, &["localhost"], 2020, 2040);
        let mismatched = codira_tls_server_config(
            cert.as_ptr() as usize,
            cert.len(),
            other_key.as_ptr() as usize,
            other_key.len(),
            0,
            0,
        );
        assert_eq!(mismatched, i64::from(TLS_ERR_CONFIG), "{}", last_error());
        assert_eq!(
            codira_tls_server_config(0, 0, 0, 0, 0, 0),
            i64::from(TLS_ERR_CONFIG)
        );
        assert_eq!(codira_tls_free_config(123_456), TLS_ERR_BAD_HANDLE);
        // A server configuration is not a client configuration.
        let (cert, key) = leaf(&pki, &["localhost"], 2020, 2040);
        let server_cfg = server_config(&cert, &key, "");
        let (listener, port) = listen();
        let socket = tcp_connect(port);
        assert_eq!(
            codira_tls_connect(socket, server_cfg, "localhost".as_ptr() as usize, 9),
            i64::from(TLS_ERR_BAD_HANDLE)
        );
        // The raw read on an unrelated handle.
        let mut b = [0u8; 4];
        assert_eq!(
            codira_tls_read(socket, b.as_mut_ptr() as usize, 4),
            i64::from(TLS_ERR_BAD_HANDLE)
        );
        let _ = codira_net_read;
        let _ = codira_net_write;
        codira_net_close(socket);
        codira_net_close(listener);
    }
}
