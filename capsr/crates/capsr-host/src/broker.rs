//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Runtime page broker (`capsr-host serve`): loads the page store into one sealed memfd, re-verifies every page, and hands the fd to same-uid clients over a unix socket.
//!
//! Start-up (SPEC S2.4, S4.1 to S4.3, S7.4):
//! 1. read and validate `manifest.json` (and its digest);
//! 2. `memfd_create("capsr:<pool>", CLOEXEC | ALLOW_SEALING | EXEC)`, retried
//!    once without `MFD_EXEC` on `EINVAL` (old kernel) or `EACCES`
//!    (`vm.memfd_noexec = 2`);
//! 3. copy `store.pages` in 2 MiB blocks, hashing every page against
//!    `store.hashes` (any mismatch: exit 1 before listening) and computing
//!    the store root (`--verify-store` compares it with the manifest);
//! 4. optional `--corrupt-page N` tamper hook (flips one byte);
//! 5. seals `F_SEAL_EXEC` (best effort), then `SHRINK | GROW | WRITE | SEAL`
//!    unless `--no-seal`;
//! 6. re-open the memfd `O_RDONLY` through `/proc/self/fd` and drop the
//!    writable descriptor, so clients never receive write access;
//! 7. bind the socket under a temporary name in a 0700 directory, chmod
//!    0600, rename into place (the path appears only once it accepts).
//!
//! Serving: one thread per connection (at most [`MAX_ACTIVE`]), a 2 s
//! deadline for the whole request, `SO_PEERCRED` check (uid must be the
//! broker's euid or 0), strict HELLO parsing. SIGINT/SIGTERM/SIGHUP unlink
//! the socket and exit 0.
//!
//! Exit statuses: 0 clean shutdown, 1 manifest or store invalid, 2 usage,
//! 3 memfd or seals unsupported (`memfd_unsupported`), 4 socket setup failed.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{DirBuilderExt, FileExt, FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use capsr_common::{
    consts::{HASH_LEN, PAGE_SIZE, PAGE_USIZE, STORE_HASHES_FILE},
    hash::leaf_hash,
    manifest::{valid_name, Manifest},
    merkle::MerkleBuilder,
    store::StoreReader,
    Hash32,
};

use crate::{
    proto::{self, Reply, Status, REQ_HEADER_LEN},
    sys,
};

/// Most connections served concurrently; further ones are closed at once.
pub const MAX_ACTIVE: usize = 64;
/// Deadline for receiving a whole request and sending the reply.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(2);
/// Byte of the page that `--corrupt-page` flips.
pub const CORRUPT_OFFSET: u64 = 2048;
/// Pages copied per block while filling the memfd (one 2 MiB node).
const FILL_BLOCK_PAGES: u64 = 512;

/// Arguments of `capsr-host serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeArgs {
    pub store: PathBuf,
    pub socket: PathBuf,
    pub pool: Option<String>,
    pub corrupt_page: Option<u64>,
    pub no_seal: bool,
    pub verify_store: bool,
}

/// A start-up failure with its exit status.
#[derive(Debug)]
pub struct BrokerError {
    pub code: i32,
    pub msg: String,
}

fn fail<T>(code: i32, msg: impl Into<String>) -> Result<T, BrokerError> {
    Err(BrokerError {
        code,
        msg: msg.into(),
    })
}

/// State shared by the connection threads.
struct Shared {
    /// Read-only re-open of the sealed memfd (or the memfd itself when
    /// `/proc` is unavailable).
    fd: File,
    reply: Reply,
    pool: String,
    euid: u32,
    active: AtomicUsize,
}

/// A prepared broker: memfd filled and sealed, socket bound.
pub struct Broker {
    shared: Arc<Shared>,
    listener: UnixListener,
    socket: PathBuf,
    socket_ino: u64,
}

/// The memfd after filling and sealing.
struct Memfd {
    file: File,
    exec_flag: bool,
    seals: u32,
    root: Hash32,
    pages: u64,
}

fn create_memfd(pool: &str) -> Result<(File, bool), BrokerError> {
    let name = format!("capsr:{pool}");
    match sys::memfd_create(&name, true) {
        Ok(fd) => Ok((File::from(fd), true)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EACCES)) => {
            match sys::memfd_create(&name, false) {
                Ok(fd) => Ok((File::from(fd), false)),
                Err(e) => fail(
                    3,
                    format!("memfd_unsupported: memfd_create without MFD_EXEC: {e}"),
                ),
            }
        }
        Err(e) => fail(3, format!("memfd_unsupported: memfd_create: {e}")),
    }
}

/// Copies and verifies the store into a new memfd.
fn fill_memfd(args: &ServeArgs, m: &Manifest, pool: &str) -> Result<Memfd, BrokerError> {
    let pages = m.store.pages;
    let reader = StoreReader::open(&args.store, pages).map_err(|e| BrokerError {
        code: 1,
        msg: e.to_string(),
    })?;
    let hp = args.store.join(STORE_HASHES_FILE);
    let hashes = File::open(&hp).map_err(|e| BrokerError {
        code: 1,
        msg: format!("open {}: {e}", hp.display()),
    })?;
    let size = pages.checked_mul(PAGE_SIZE).ok_or_else(|| BrokerError {
        code: 1,
        msg: "store size overflows".into(),
    })?;
    let (file, exec_flag) = create_memfd(pool)?;
    file.set_len(size).map_err(|e| BrokerError {
        code: 3,
        msg: format!("ftruncate memfd: {e}"),
    })?;

    let mut merkle = MerkleBuilder::new();
    let mut buf = vec![0u8; PAGE_USIZE * FILL_BLOCK_PAGES as usize];
    let mut hb = vec![0u8; HASH_LEN * FILL_BLOCK_PAGES as usize];
    let mut n = 0u64;
    while n < pages {
        let k = (pages - n).min(FILL_BLOCK_PAGES);
        let bytes = k as usize * PAGE_USIZE;
        reader.read_pages(n, &mut buf[..bytes]).map_err(|e| BrokerError {
            code: 1,
            msg: e.to_string(),
        })?;
        hashes
            .read_exact_at(&mut hb[..k as usize * HASH_LEN], n * HASH_LEN as u64)
            .map_err(|e| BrokerError {
                code: 1,
                msg: format!("read store.hashes: {e}"),
            })?;
        for i in 0..k as usize {
            let got = leaf_hash(&buf[i * PAGE_USIZE..(i + 1) * PAGE_USIZE]);
            if got.0[..] != hb[i * HASH_LEN..(i + 1) * HASH_LEN] {
                return fail(
                    1,
                    format!(
                        "store page {} does not match store.hashes; refusing to serve",
                        n + i as u64
                    ),
                );
            }
            merkle.push_leaf(got);
        }
        file.write_all_at(&buf[..bytes], n * PAGE_SIZE)
            .map_err(|e| BrokerError {
                code: 3,
                msg: format!("write memfd: {e}"),
            })?;
        n += k;
    }
    let root = merkle.finish();
    if args.verify_store && root != m.store.root {
        return fail(
            1,
            format!(
                "store root {root} differs from manifest store.root {}",
                m.store.root
            ),
        );
    }

    if let Some(p) = args.corrupt_page {
        // Test hook (SPEC R4.4): simulate a faulty broker after the check.
        let off = p * PAGE_SIZE + CORRUPT_OFFSET;
        let mut b = [0u8; 1];
        file.read_exact_at(&mut b, off)
            .and_then(|()| file.write_all_at(&[b[0] ^ 0xff], off))
            .map_err(|e| BrokerError {
                code: 3,
                msg: format!("corrupt page: {e}"),
            })?;
    }

    if !args.no_seal {
        // F_SEAL_EXEC must come before F_SEAL_SEAL; kernels before 6.3 do
        // not know it (EINVAL), which is fine.
        if let Err(e) = sys::add_seals(file.as_fd(), sys::F_SEAL_EXEC) {
            if e.raw_os_error() != Some(libc::EINVAL) {
                return fail(3, format!("memfd_unsupported: F_SEAL_EXEC: {e}"));
            }
        }
        let want = sys::F_SEAL_SHRINK | sys::F_SEAL_GROW | sys::F_SEAL_WRITE | sys::F_SEAL_SEAL;
        sys::add_seals(file.as_fd(), want).map_err(|e| BrokerError {
            code: 3,
            msg: format!("memfd_unsupported: F_ADD_SEALS: {e}"),
        })?;
    }
    let seals = sys::get_seals(file.as_fd()).map_err(|e| BrokerError {
        code: 3,
        msg: format!("memfd_unsupported: F_GET_SEALS: {e}"),
    })?;
    Ok(Memfd {
        file,
        exec_flag,
        seals,
        root,
        pages,
    })
}

/// Ensures the socket's directory exists, is owned by the broker's euid
/// and has mode 0700 (SPEC R7.3). A missing directory is created 0700. An
/// existing one owned by the broker is tightened to 0700 unless it is
/// world-writable or sticky (such as /tmp), which is refused.
fn prepare_socket_dir(dir: &Path, euid: u32) -> Result<(), BrokerError> {
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| BrokerError {
                code: 4,
                msg: format!("create socket directory {}: {e}", dir.display()),
            })?;
    }
    let md = fs::metadata(dir).map_err(|e| BrokerError {
        code: 4,
        msg: format!("stat {}: {e}", dir.display()),
    })?;
    if !md.is_dir() {
        return fail(4, format!("{} is not a directory", dir.display()));
    }
    if md.uid() != euid {
        return fail(
            4,
            format!(
                "socket directory {} is owned by uid {}, not by the broker (uid {euid})",
                dir.display(),
                md.uid()
            ),
        );
    }
    let mode = md.mode() & 0o7777;
    if mode & 0o777 != 0o700 || mode & 0o7000 != 0 {
        if mode & 0o1002 != 0 {
            return fail(
                4,
                format!(
                    "socket directory {} has mode {mode:04o} (shared/sticky); use a private directory, \
                     which the broker creates with mode 0700 when it does not exist",
                    dir.display()
                ),
            );
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| BrokerError {
            code: 4,
            msg: format!("chmod 0700 {}: {e}", dir.display()),
        })?;
        eprintln!(
            "capsr-host serve: tightened socket directory {} from {mode:04o} to 0700",
            dir.display()
        );
    }
    Ok(())
}

fn bind_socket(path: &Path, euid: u32) -> Result<(UnixListener, u64), BrokerError> {
    let name = path
        .file_name()
        .ok_or_else(|| BrokerError {
            code: 2,
            msg: format!("--socket {} has no file name", path.display()),
        })?
        .to_string_lossy()
        .into_owned();
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    prepare_socket_dir(&dir, euid)?;
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_socket() => {
            if sys::connect_unix(path, Duration::from_millis(200)).is_ok() {
                return fail(4, format!("{} is served by a running broker", path.display()));
            }
            fs::remove_file(path).map_err(|e| BrokerError {
                code: 4,
                msg: format!("remove stale socket {}: {e}", path.display()),
            })?;
        }
        Ok(_) => return fail(4, format!("{} exists and is not a socket", path.display())),
        Err(_) => {}
    }
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let listener = UnixListener::bind(&tmp).map_err(|e| BrokerError {
        code: 4,
        msg: format!("bind {}: {e}", tmp.display()),
    })?;
    let finish = || -> io::Result<u64> {
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, path)?;
        Ok(fs::symlink_metadata(path)?.ino())
    };
    match finish() {
        Ok(ino) => Ok((listener, ino)),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            fail(4, format!("publish socket {}: {e}", path.display()))
        }
    }
}

impl Broker {
    /// Validates the store, fills and seals the memfd and binds the socket.
    pub fn prepare(args: &ServeArgs) -> Result<(Broker, serde_json::Value), BrokerError> {
        let t0 = Instant::now();
        let euid = sys::euid();
        let pool = args.pool.clone().unwrap_or_else(|| format!("uid{euid}"));
        if !valid_name(&pool) {
            return fail(
                2,
                format!("--pool {pool:?}: 1 to 64 characters of [A-Za-z0-9_.-]"),
            );
        }
        let (m, digest) = Manifest::load_with_digest(&args.store).map_err(|e| BrokerError {
            code: 1,
            msg: e.to_string(),
        })?;
        if let Some(p) = args.corrupt_page {
            if p >= m.store.pages {
                return fail(
                    2,
                    format!("--corrupt-page {p}: the store has {} pages", m.store.pages),
                );
            }
        }
        let memfd = fill_memfd(args, &m, &pool)?;
        // R7.4: hand out an O_RDONLY re-open; keep no writable fd.
        let proc_path = format!("/proc/self/fd/{}", memfd.file.as_raw_fd());
        let (fd, fd_mode) = match File::open(&proc_path) {
            Ok(ro) => (ro, "rdonly"),
            Err(e) => {
                eprintln!("capsr-host serve: cannot re-open memfd read-only ({e}); serving the original fd");
                (memfd.file, "rdwr")
            }
        };
        let (listener, socket_ino) = bind_socket(&args.socket, euid)?;
        let reply = Reply {
            status: Status::Ok as u32,
            store_pages: memfd.pages,
            store_root: memfd.root,
            manifest_digest: digest,
            seals: memfd.seals,
        };
        let ready = serde_json::json!({
            "event": "ready",
            "pid": std::process::id(),
            "socket": args.socket.display().to_string(),
            "pool": pool,
            "store_pages": memfd.pages,
            "store_root": memfd.root.to_hex(),
            "manifest_digest": digest.to_hex(),
            "seals": memfd.seals,
            "memfd_exec": memfd.exec_flag,
            "fd": fd_mode,
            "corrupt_page": args.corrupt_page,
            "fill_ms": t0.elapsed().as_millis() as u64,
        });
        Ok((
            Broker {
                shared: Arc::new(Shared {
                    fd,
                    reply,
                    pool,
                    euid,
                    active: AtomicUsize::new(0),
                }),
                listener,
                socket: args.socket.clone(),
                socket_ino,
            },
            ready,
        ))
    }

    /// Serves until a termination signal arrives. `signals` must have been
    /// blocked before any thread was spawned.
    pub fn run(self, signals: sys::SignalSet) -> i32 {
        let socket = self.socket.clone();
        let ino = self.socket_ino;
        std::thread::spawn(move || {
            let sig = signals.wait().unwrap_or(0);
            // Only unlink the socket if it is still ours.
            if fs::symlink_metadata(&socket).is_ok_and(|m| m.ino() == ino) {
                let _ = fs::remove_file(&socket);
            }
            eprintln!("capsr-host serve: signal {sig}, socket removed, exiting");
            std::process::exit(0);
        });
        for conn in self.listener.incoming() {
            match conn {
                Ok(s) => {
                    let sh = Arc::clone(&self.shared);
                    if sh.active.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE {
                        sh.active.fetch_sub(1, Ordering::SeqCst);
                        drop(s);
                        continue;
                    }
                    let spawned = std::thread::Builder::new()
                        .name("capsr-conn".into())
                        .spawn(move || {
                            handle(&sh, &s);
                            sh.active.fetch_sub(1, Ordering::SeqCst);
                        });
                    if spawned.is_err() {
                        self.shared.active.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                Err(e) => {
                    eprintln!("capsr-host serve: accept: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        0
    }
}

/// Reads exactly `buf.len()` bytes before `deadline`.
fn read_exact_by(s: &UnixStream, buf: &mut [u8], deadline: Instant) -> io::Result<()> {
    let mut got = 0;
    let mut r = s;
    while got < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "request deadline"));
        }
        s.set_read_timeout(Some(left))?;
        match r.read(&mut buf[got..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short request")),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request deadline passed (slow client)",
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn send_error(s: &UnixStream, st: Status) {
    let mut w = s;
    let _ = w.write_all(&Reply::error(st).encode());
}

/// One connection: credentials, request, reply.
fn handle(sh: &Shared, s: &UnixStream) {
    let deadline = Instant::now() + REQUEST_DEADLINE;
    if s.set_write_timeout(Some(REQUEST_DEADLINE)).is_err() {
        return;
    }
    let cred = match sys::peer_cred(s) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("capsr-host serve: SO_PEERCRED: {e}");
            return;
        }
    };
    if cred.uid != sh.euid && cred.uid != 0 {
        eprintln!(
            "capsr-host serve: refusing peer pid {} uid {} (broker uid {})",
            cred.pid, cred.uid, sh.euid
        );
        send_error(s, Status::PeerRefused);
        return;
    }
    let mut h = [0u8; REQ_HEADER_LEN];
    if let Err(e) = read_exact_by(s, &mut h, deadline) {
        eprintln!("capsr-host serve: peer pid {}: {e}", cred.pid);
        return;
    }
    let pool_len = match proto::parse_request_header(&h) {
        Ok(n) => n,
        Err(st) => {
            eprintln!("capsr-host serve: peer pid {}: malformed HELLO", cred.pid);
            send_error(s, st);
            return;
        }
    };
    let mut pool = vec![0u8; pool_len];
    if let Err(e) = read_exact_by(s, &mut pool, deadline) {
        eprintln!("capsr-host serve: peer pid {}: {e}", cred.pid);
        return;
    }
    match proto::parse_pool(&pool) {
        Ok(p) if p.is_empty() || p == sh.pool => {}
        Ok(p) => {
            eprintln!(
                "capsr-host serve: peer pid {} asked for unknown pool {p:?}",
                cred.pid
            );
            send_error(s, Status::UnknownPool);
            return;
        }
        Err(st) => {
            send_error(s, st);
            return;
        }
    }
    if let Err(e) = sys::send_with_fd(s, &sh.reply.encode(), Some(sh.fd.as_fd())) {
        eprintln!("capsr-host serve: reply to pid {}: {e}", cred.pid);
    }
}

/// `capsr-host serve`: returns the process exit status.
pub fn serve(args: &ServeArgs) -> i32 {
    // Block termination signals before any thread exists so that only the
    // signal thread receives them.
    let signals = match sys::block_termination_signals() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("capsr-host serve: cannot block signals: {e}");
            return 4;
        }
    };
    match Broker::prepare(args) {
        Ok((b, ready)) => {
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "{ready}");
            let _ = out.flush();
            drop(out);
            b.run(signals)
        }
        Err(e) => {
            eprintln!("capsr-host serve: error: {}", e.msg);
            e.code
        }
    }
}
