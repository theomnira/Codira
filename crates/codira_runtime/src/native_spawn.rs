//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The child-process services of `std/process/process.code`: start a program
//!   with arguments, environment changes, a working directory and chosen
//!   standard streams; wait for it, poll it, kill it, and read its id.
//!
//! Every entry point that starts or controls a child is here, so a
//! capability layer can gate them together.
//!
//! **Bounded runs.** `codira_process_collect` reads a child's piped outputs
//! and waits for it, up to a time and a number of bytes. When either is
//! passed, the child is killed; a child started in its own process group
//! (`env_mode` bit 1, Unix) takes its whole group with it, so that nothing it
//! started keeps running. Windows has no such group here: only the child is
//! killed. The reading is done on threads of its own, so a grandchild that
//! holds a pipe open cannot hold up the caller past the time limit.
//!
//! **Starting.** `codira_process_spawn` runs `program` directly with
//! `execvp`-style lookup in `PATH` (no shell: nothing is interpreted, so no
//! argument can inject a command). Arguments are one byte string of
//! NUL-terminated arguments; environment changes are one byte string of
//! NUL-terminated `NAME=value` entries, added to the inherited environment, or
//! replacing it when `env_mode` is 1. A working directory of length 0
//! inherits. `stdio` holds three 2-bit fields (stdin bits 0-1, stdout 2-3,
//! stderr 4-5): 0 inherit, 1 pipe, 2 null device. For each piped stream the
//! runtime writes a *file handle* (the `codira_fs_*` handles of `native_fs`) to
//! `pipes_addr + 8 * stream`: the program writes to a child's stdin and reads
//! its stdout and stderr with `codira_fs_write`/`codira_fs_read`, and closes
//! the stdin handle to send end-of-file. Unpiped slots are 0. The returned
//! value is a process handle (positive).
//!
//! **Waiting.** `codira_process_wait` blocks (it releases the task's worker
//! and parks for the collector, like file reads) and returns the status: the
//! exit code (0..=255), or `256 + n` when the child was ended by signal `n`
//! (Unix). The handle is spent by a successful wait. `codira_process_try_wait`
//! is the same without blocking; `PROC_RUNNING` when it has not ended.
//! `codira_process_kill` ends the child (`SIGKILL`; `TerminateProcess` on
//! Windows). A child never waited for stays a zombie until this process
//! exits: wait for it, or `codira_process_free` it knowing so.
//!
//! The deadlock to avoid: a child that fills a pipe the program is not
//! reading blocks, and a program that waits for it before reading blocks too.
//! Read the output (to end of file), then wait.

use std::{
    fs::File,
    io::{self, Read},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;

use crate::{
    native_fs::register_file, native_handles::HandleTable, FunctionDefinition,
    IntoFunctionDefinition,
};

/// A pointer, length or option was refused.
pub const PROC_ERR_INVALID_ARGUMENT: i32 = -1;
/// The program was not found.
pub const PROC_ERR_NOT_FOUND: i32 = -2;
/// The program or directory may not be used.
pub const PROC_ERR_PERMISSION_DENIED: i32 = -3;
/// Any other operating-system failure.
pub const PROC_ERR_OS: i32 = -4;
/// A table is full.
pub const PROC_ERR_LIMIT: i32 = -5;
/// The handle is not a live process.
pub const PROC_ERR_BAD_HANDLE: i32 = -6;
/// `codira_process_try_wait`: the child has not ended.
pub const PROC_RUNNING: i64 = -100;

/// `codira_process_collect` outcomes.
const COLLECT_DONE: i64 = 0;
const COLLECT_TIMED_OUT: i64 = 1;
const COLLECT_TOO_MUCH: i64 = 2;

struct Proc {
    pid: u32,
    /// Whether the child leads a process group of its own (Unix).
    own_group: bool,
    child: Mutex<Child>,
}

static PROCS: Mutex<HandleTable<Arc<Proc>>> = Mutex::new(HandleTable::new(7));

/// # Safety
///
/// When the checks pass the range must be readable.
unsafe fn bytes<'a>(addr: usize, len: usize) -> Option<&'a [u8]> {
    if len > isize::MAX as usize || (addr == 0 && len != 0) {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    // Safety: the caller's contract.
    Some(unsafe { std::slice::from_raw_parts(addr as *const u8, len) })
}

/// Splits NUL-terminated strings; `None` if not UTF-8 or not terminated.
fn strings(blob: &[u8]) -> Option<Vec<&str>> {
    if blob.is_empty() {
        return Some(Vec::new());
    }
    let (body, last) = blob.split_at(blob.len() - 1);
    if last != [0] {
        return None;
    }
    body.split(|b| *b == 0)
        .map(|part| std::str::from_utf8(part).ok())
        .collect()
}

fn error_code(error: &io::Error) -> i32 {
    match error.kind() {
        io::ErrorKind::NotFound => PROC_ERR_NOT_FOUND,
        io::ErrorKind::PermissionDenied => PROC_ERR_PERMISSION_DENIED,
        io::ErrorKind::InvalidInput => PROC_ERR_INVALID_ARGUMENT,
        _ => PROC_ERR_OS,
    }
}

fn stdio_for(mode: u32) -> Option<Stdio> {
    match mode {
        0 => Some(Stdio::inherit()),
        1 => Some(Stdio::piped()),
        2 => Some(Stdio::null()),
        _ => None,
    }
}

#[cfg(unix)]
fn into_file<T: Into<std::os::fd::OwnedFd>>(pipe: T) -> File {
    File::from(pipe.into())
}

#[cfg(windows)]
fn into_file<T: Into<std::os::windows::io::OwnedHandle>>(pipe: T) -> File {
    File::from(pipe.into())
}

fn status_word(status: ExitStatus) -> i64 {
    if let Some(code) = status.code() {
        return i64::from(code & 0xff);
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 256 + i64::from(signal);
    }
    i64::from(PROC_ERR_OS)
}

/// Starts a program. See the module docs for the arguments. Returns a process
/// handle (positive) or a negative `PROC_ERR_*` code; on failure no pipe
/// handle is left open.
#[allow(clippy::too_many_arguments)]
pub extern "C" fn codira_process_spawn(
    prog_addr: usize,
    prog_len: usize,
    args_addr: usize,
    args_len: usize,
    env_addr: usize,
    env_len: usize,
    env_mode: u32,
    cwd_addr: usize,
    cwd_len: usize,
    stdio: u32,
    pipes_addr: usize,
) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(prog), Some(args), Some(env), Some(cwd)) = (
        unsafe { bytes(prog_addr, prog_len) },
        unsafe { bytes(args_addr, args_len) },
        unsafe { bytes(env_addr, env_len) },
        unsafe { bytes(cwd_addr, cwd_len) },
    ) else {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    };
    let (Ok(prog), Some(args), Some(env), Ok(cwd)) = (
        std::str::from_utf8(prog),
        strings(args),
        strings(env),
        std::str::from_utf8(cwd),
    ) else {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    };
    if prog.is_empty() || prog.contains('\0') || stdio >> 6 != 0 || env_mode > 3 {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    }
    let modes = [stdio & 3, (stdio >> 2) & 3, (stdio >> 4) & 3];
    let (Some(stdin), Some(stdout), Some(stderr)) = (
        stdio_for(modes[0]),
        stdio_for(modes[1]),
        stdio_for(modes[2]),
    ) else {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    };
    if modes.contains(&1) && pipes_addr == 0 {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    }
    let mut command = Command::new(prog);
    command
        .args(args)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    if env_mode & 1 != 0 {
        command.env_clear();
    }
    let own_group = env_mode & 2 != 0;
    #[cfg(unix)]
    if own_group {
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    for entry in env {
        let Some((name, value)) = entry.split_once('=') else {
            return i64::from(PROC_ERR_INVALID_ARGUMENT);
        };
        if name.is_empty() {
            return i64::from(PROC_ERR_INVALID_ARGUMENT);
        }
        command.env(name, value);
    }
    if !cwd.is_empty() {
        command.current_dir(cwd);
    }
    let mut child = match crate::tasks::blocking_io(|| command.spawn()) {
        Ok(child) => child,
        Err(error) => return i64::from(error_code(&error)),
    };
    let pid = child.id();
    // Register the pipes before the process, so a full table leaves nothing
    // behind but a child we kill.
    let mut handles = [0i64; 3];
    let mut registered: Vec<i64> = Vec::new();
    let streams = [
        child.stdin.take().map(|p| (into_file(p), false, true)),
        child.stdout.take().map(|p| (into_file(p), true, false)),
        child.stderr.take().map(|p| (into_file(p), true, false)),
    ];
    for (slot, stream) in streams.into_iter().enumerate() {
        if let Some((file, readable, writable)) = stream {
            match register_file(file, readable, writable) {
                Some(handle) => {
                    handles[slot] = handle;
                    registered.push(handle);
                }
                None => {
                    for handle in registered {
                        crate::native_fs::codira_fs_close(handle);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return i64::from(PROC_ERR_LIMIT);
                }
            }
        }
    }
    let proc = Arc::new(Proc {
        pid,
        own_group,
        child: Mutex::new(child),
    });
    match PROCS.lock().insert(proc) {
        Ok(handle) => {
            if pipes_addr != 0 {
                for (i, pipe) in handles.iter().enumerate() {
                    // Safety: the program passes 24 writable bytes.
                    unsafe { ((pipes_addr + 8 * i) as *mut i64).write_unaligned(*pipe) };
                }
            }
            handle
        }
        Err(proc) => {
            for handle in registered {
                crate::native_fs::codira_fs_close(handle);
            }
            let _ = proc.child.lock().kill();
            let _ = proc.child.lock().wait();
            i64::from(PROC_ERR_LIMIT)
        }
    }
}

fn proc_for(handle: i64) -> Result<Arc<Proc>, i64> {
    PROCS
        .lock()
        .get(handle)
        .cloned()
        .ok_or(i64::from(PROC_ERR_BAD_HANDLE))
}

/// The operating-system id of the child.
pub extern "C" fn codira_process_id(handle: i64) -> i64 {
    match proc_for(handle) {
        Ok(proc) => i64::from(proc.pid),
        Err(code) => code,
    }
}

/// Waits for the child to end and returns its status word (module docs); the
/// handle is spent. May block.
pub extern "C" fn codira_process_wait(handle: i64) -> i64 {
    let proc = match proc_for(handle) {
        Ok(proc) => proc,
        Err(code) => return code,
    };
    let result = crate::tasks::blocking_io(|| proc.child.lock().wait());
    match result {
        Ok(status) => {
            PROCS.lock().remove(handle);
            status_word(status)
        }
        Err(_) => i64::from(PROC_ERR_OS),
    }
}

/// Like `codira_process_wait` but returns `PROC_RUNNING` at once if the child
/// has not ended.
pub extern "C" fn codira_process_try_wait(handle: i64) -> i64 {
    let proc = match proc_for(handle) {
        Ok(proc) => proc,
        Err(code) => return code,
    };
    // A wait in progress holds the child's lock; then it has not ended yet.
    let Some(mut child) = proc.child.try_lock() else {
        return PROC_RUNNING;
    };
    match child.try_wait() {
        Ok(Some(status)) => {
            drop(child);
            PROCS.lock().remove(handle);
            status_word(status)
        }
        Ok(None) => PROC_RUNNING,
        Err(_) => i64::from(PROC_ERR_OS),
    }
}

/// Ends the child (`SIGKILL`). Returns 0, or an error; ending a child that
/// has already ended is not an error.
pub extern "C" fn codira_process_kill(handle: i64) -> i32 {
    let proc = match proc_for(handle) {
        Ok(proc) => proc,
        Err(code) => return code as i32,
    };
    let guard = proc.child.try_lock();
    match guard {
        Some(mut child) => match child.kill() {
            Ok(()) => 0,
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => 0,
            Err(_) => PROC_ERR_OS,
        },
        None => {
            // A wait holds the lock, so the child is not yet reaped and its id
            // is still ours.
            #[cfg(unix)]
            {
                // Safety: `kill(2)` with a pid we have not reaped.
                if unsafe { libc::kill(proc.pid as libc::pid_t, libc::SIGKILL) } == 0 {
                    0
                } else {
                    PROC_ERR_OS
                }
            }
            #[cfg(not(unix))]
            {
                PROC_ERR_OS
            }
        }
    }
}

/// Forgets the child without waiting: the handle is spent and the child runs
/// on, a zombie when it ends until this process exits.
pub extern "C" fn codira_process_free(handle: i64) -> i32 {
    if PROCS.lock().remove(handle).is_some() {
        0
    } else {
        PROC_ERR_BAD_HANDLE
    }
}

/// What the outputs of finished `codira_process_collect` calls hold until
/// they are copied out.
static CAPTURES: Mutex<HandleTable<Arc<[Vec<u8>; 2]>>> = Mutex::new(HandleTable::new(11));

/// Kills the child, and its process group if it leads one. The child has not
/// been reaped, so its id is still its own.
fn kill_all(proc: &Proc, child: &mut Child) {
    #[cfg(unix)]
    if proc.own_group {
        // Safety: `kill(2)` with the group of a child not yet reaped.
        unsafe { libc::kill(-(proc.pid as libc::pid_t), libc::SIGKILL) };
    }
    let _ = proc.own_group;
    let _ = child.kill();
}

/// Reads `streams` to their ends and waits for the child, until `deadline`.
/// `Err` is the outcome: a limit that was passed, or an operating-system
/// error (negative). The child is still unreaped then.
fn collect(
    child: &mut Child,
    streams: [Option<Arc<File>>; 2],
    deadline: Option<Instant>,
    max_bytes: u64,
) -> Result<(ExitStatus, [Vec<u8>; 2]), i64> {
    let left = || {
        deadline.map_or(Duration::MAX, |d| {
            d.saturating_duration_since(Instant::now())
        })
    };
    let (send, receive) = mpsc::channel::<(usize, Option<Vec<u8>>)>();
    let total = Arc::new(AtomicU64::new(0));
    let mut open = 0;
    for (which, stream) in streams.into_iter().enumerate() {
        let Some(file) = stream else {
            continue;
        };
        let (send, total) = (send.clone(), Arc::clone(&total));
        std::thread::Builder::new()
            .name("codira-collect".to_string())
            .spawn(move || {
                let mut data = Vec::new();
                let mut chunk = vec![0; 65536];
                loop {
                    // A failed read ends the stream, as its end does.
                    let n = match (&*file).read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    if total.fetch_add(n as u64, Ordering::SeqCst) + n as u64 > max_bytes {
                        let _ = send.send((which, None));
                        return;
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                let _ = send.send((which, Some(data)));
            })
            .map_err(|_| i64::from(PROC_ERR_OS))?;
        open += 1;
    }
    let mut outputs = [Vec::new(), Vec::new()];
    while open > 0 {
        match receive.recv_timeout(left()) {
            Ok((which, Some(data))) => {
                outputs[which] = data;
                open -= 1;
            }
            Ok((_, None)) => return Err(COLLECT_TOO_MUCH),
            Err(_) => return Err(COLLECT_TIMED_OUT),
        }
    }
    let mut pause = Duration::from_micros(50);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok((status, outputs)),
            Ok(None) if left().is_zero() => return Err(COLLECT_TIMED_OUT),
            Ok(None) => {
                std::thread::sleep(pause.min(left()));
                pause = (pause * 2).min(Duration::from_millis(10));
            }
            Err(_) => return Err(i64::from(PROC_ERR_OS)),
        }
    }
}

/// Reads the child's outputs from the file handles `stdout` and `stderr` (0
/// for one that is not piped) and waits for it, for at most `timeout_ms`
/// milliseconds and `max_bytes` bytes of output in all. The handle is spent
/// in every case, and a child that passed a limit is killed and reaped.
///
/// Returns the outcome (0 done, 1 out of time, 2 too much output) or a
/// negative `PROC_ERR_*` code. When done, four `i64`s are written at
/// `out_addr`: the status word, a capture id for `codira_process_captured`,
/// and the lengths of the two outputs. May block.
pub extern "C" fn codira_process_collect(
    handle: i64,
    stdout: i64,
    stderr: i64,
    timeout_ms: u64,
    max_bytes: u64,
    out_addr: usize,
) -> i64 {
    if out_addr == 0 {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    }
    let proc = match proc_for(handle) {
        Ok(proc) => proc,
        Err(code) => return code,
    };
    let mut streams = [None, None];
    for (stream, file) in streams.iter_mut().zip([stdout, stderr]) {
        if file != 0 {
            match crate::native_fs::file_for(file, true, false) {
                Ok(file) => *stream = Some(file),
                Err(_) => return i64::from(PROC_ERR_BAD_HANDLE),
            }
        }
    }
    // A time too far ahead to name is no limit.
    let deadline = Instant::now().checked_add(Duration::from_millis(timeout_ms));
    let result = crate::tasks::blocking_io(|| {
        let mut child = proc.child.lock();
        let result = collect(&mut child, streams, deadline, max_bytes);
        if result.is_err() {
            kill_all(&proc, &mut child);
            let _ = child.wait();
        }
        result
    });
    PROCS.lock().remove(handle);
    let (status, outputs) = match result {
        Ok(done) => done,
        Err(outcome) => return outcome,
    };
    let lengths = [outputs[0].len(), outputs[1].len()];
    let Ok(capture) = CAPTURES.lock().insert(Arc::new(outputs)) else {
        return i64::from(PROC_ERR_LIMIT);
    };
    let words = [
        status_word(status),
        capture,
        lengths[0] as i64,
        lengths[1] as i64,
    ];
    // Safety: the program passes 32 writable bytes.
    unsafe { (out_addr as *mut [i64; 4]).write_unaligned(words) };
    COLLECT_DONE
}

/// Copies up to `cap` bytes of output `which` (0 stdout, 1 stderr) of a
/// capture, from `offset`, to `addr`, and returns how many. `which` 2 forgets
/// the capture. A capture that is not there gives `PROC_ERR_BAD_HANDLE`.
pub extern "C" fn codira_process_captured(
    capture: i64,
    which: u64,
    offset: u64,
    addr: usize,
    cap: usize,
) -> i64 {
    if which == 2 {
        return match CAPTURES.lock().remove(capture) {
            Some(_) => 0,
            None => i64::from(PROC_ERR_BAD_HANDLE),
        };
    }
    let Some(outputs) = CAPTURES.lock().get(capture).cloned() else {
        return i64::from(PROC_ERR_BAD_HANDLE);
    };
    let (Some(data), Ok(offset)) = (outputs.get(which as usize), usize::try_from(offset)) else {
        return i64::from(PROC_ERR_INVALID_ARGUMENT);
    };
    let rest = data.get(offset..).unwrap_or_default();
    let n = rest.len().min(cap);
    if n > 0 {
        if addr == 0 {
            return i64::from(PROC_ERR_INVALID_ARGUMENT);
        }
        // Safety: the caller made room for `cap` bytes, and `n <= cap`.
        unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), addr as *mut u8, n) };
    }
    n as i64
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_process_spawn
                as extern "C" fn(
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                    u32,
                    usize,
                    usize,
                    u32,
                    usize,
                ) -> i64,
            "codira_process_spawn",
        ),
        IntoFunctionDefinition::into(
            codira_process_id as extern "C" fn(i64) -> i64,
            "codira_process_id",
        ),
        IntoFunctionDefinition::into(
            codira_process_wait as extern "C" fn(i64) -> i64,
            "codira_process_wait",
        ),
        IntoFunctionDefinition::into(
            codira_process_try_wait as extern "C" fn(i64) -> i64,
            "codira_process_try_wait",
        ),
        IntoFunctionDefinition::into(
            codira_process_kill as extern "C" fn(i64) -> i32,
            "codira_process_kill",
        ),
        IntoFunctionDefinition::into(
            codira_process_free as extern "C" fn(i64) -> i32,
            "codira_process_free",
        ),
        IntoFunctionDefinition::into(
            codira_process_collect as extern "C" fn(i64, i64, i64, u64, u64, usize) -> i64,
            "codira_process_collect",
        ),
        IntoFunctionDefinition::into(
            codira_process_captured as extern "C" fn(i64, u64, u64, usize, usize) -> i64,
            "codira_process_captured",
        ),
    ]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::native_fs::{codira_fs_close, codira_fs_read, codira_fs_write};

    fn blob(items: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for item in items {
            out.extend_from_slice(item.as_bytes());
            out.push(0);
        }
        out
    }

    struct Spawned {
        handle: i64,
        pipes: [i64; 3],
    }

    fn spawn(prog: &str, args: &[&str], env: &[&str], mode: u32, cwd: &str, stdio: u32) -> Spawned {
        let (a, e) = (blob(args), blob(env));
        let mut pipes = [0i64; 3];
        let handle = codira_process_spawn(
            prog.as_ptr() as usize,
            prog.len(),
            a.as_ptr() as usize,
            a.len(),
            e.as_ptr() as usize,
            e.len(),
            mode,
            cwd.as_ptr() as usize,
            cwd.len(),
            stdio,
            pipes.as_mut_ptr() as usize,
        );
        Spawned { handle, pipes }
    }

    fn read_all(handle: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = codira_fs_read(handle, buf.as_mut_ptr() as usize, buf.len());
            assert!(n >= 0, "read: {n}");
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }

    const PIPE_OUT: u32 = 1 << 2;
    const PIPE_ERR: u32 = 1 << 4;
    const PIPE_IN: u32 = 1;
    const NULL_ALL: u32 = 2 | (2 << 2) | (2 << 4);

    #[test]
    fn exit_codes_signals_and_missing_programs() {
        let child = spawn("sh", &["-c", "exit 7"], &[], 0, "", NULL_ALL);
        assert!(child.handle > 0, "{}", child.handle);
        assert!(codira_process_id(child.handle) > 0);
        assert_eq!(codira_process_wait(child.handle), 7);
        // The handle is spent.
        assert_eq!(
            codira_process_wait(child.handle),
            i64::from(PROC_ERR_BAD_HANDLE)
        );
        let child = spawn("sh", &["-c", "kill -TERM $$"], &[], 0, "", NULL_ALL);
        assert_eq!(codira_process_wait(child.handle), 256 + 15);
        let child = spawn("/no/such/program", &[], &[], 0, "", NULL_ALL);
        assert_eq!(child.handle, i64::from(PROC_ERR_NOT_FOUND));
        let child = spawn("", &[], &[], 0, "", NULL_ALL);
        assert_eq!(child.handle, i64::from(PROC_ERR_INVALID_ARGUMENT));
        // Arguments are passed as given, never through a shell.
        let child = spawn(
            "sh",
            &["-c", "test \"$0\" = '$(echo x)'", "$(echo x)"],
            &[],
            0,
            "",
            NULL_ALL,
        );
        assert_eq!(codira_process_wait(child.handle), 0);
    }

    #[test]
    fn pipes_carry_stdin_stdout_and_stderr() {
        let child = spawn("cat", &[], &[], 0, "", PIPE_IN | PIPE_OUT | (2 << 4));
        assert!(child.handle > 0);
        let [stdin, stdout, stderr] = child.pipes;
        assert!(stdin > 0 && stdout > 0 && stderr == 0);
        let data = b"round trip through a child";
        assert_eq!(
            codira_fs_write(stdin, data.as_ptr() as usize, data.len()),
            data.len() as i64
        );
        assert_eq!(codira_fs_close(stdin), 0);
        assert_eq!(read_all(stdout), data);
        assert_eq!(codira_fs_close(stdout), 0);
        assert_eq!(codira_process_wait(child.handle), 0);

        let child = spawn(
            "sh",
            &["-c", "echo out; echo err >&2; exit 3"],
            &[],
            0,
            "",
            PIPE_OUT | PIPE_ERR,
        );
        assert_eq!(read_all(child.pipes[1]), b"out\n");
        assert_eq!(read_all(child.pipes[2]), b"err\n");
        codira_fs_close(child.pipes[1]);
        codira_fs_close(child.pipes[2]);
        assert_eq!(codira_process_wait(child.handle), 3);
        // A piped stream without a place to put the handle is refused.
        let prog = "cat";
        let none = codira_process_spawn(
            prog.as_ptr() as usize,
            prog.len(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            PIPE_OUT,
            0,
        );
        assert_eq!(none, i64::from(PROC_ERR_INVALID_ARGUMENT));
    }

    #[test]
    fn environment_and_directory_are_the_childs() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let cwd = cwd.to_str().unwrap();
        let child = spawn(
            "sh",
            &["-c", "echo \"$CODIRA_CHILD_VAR|$PWD\""],
            &["CODIRA_CHILD_VAR=héllo"],
            0,
            cwd,
            PIPE_OUT | (2 << 4) | 2,
        );
        assert_eq!(
            read_all(child.pipes[1]),
            format!("héllo|{cwd}\n").as_bytes()
        );
        codira_fs_close(child.pipes[1]);
        assert_eq!(codira_process_wait(child.handle), 0);
        // env_mode 1 clears the inherited environment: only PATH is given.
        let child = spawn(
            "/bin/sh",
            &["-c", "echo \"[$HOME][$CODIRA_CHILD_VAR]\""],
            &["CODIRA_CHILD_VAR=x"],
            1,
            "",
            PIPE_OUT | (2 << 4) | 2,
        );
        assert_eq!(read_all(child.pipes[1]), b"[][x]\n");
        codira_fs_close(child.pipes[1]);
        assert_eq!(codira_process_wait(child.handle), 0);
        let missing = spawn("sh", &["-c", "true"], &[], 0, "/no/such/dir", NULL_ALL);
        assert_eq!(missing.handle, i64::from(PROC_ERR_NOT_FOUND));
        let bad = spawn("sh", &[], &["NOEQUALS"], 0, "", NULL_ALL);
        assert_eq!(bad.handle, i64::from(PROC_ERR_INVALID_ARGUMENT));
    }

    #[test]
    fn running_children_can_be_polled_and_killed() {
        let child = spawn("sleep", &["30"], &[], 0, "", NULL_ALL);
        assert!(child.handle > 0);
        assert_eq!(codira_process_try_wait(child.handle), PROC_RUNNING);
        assert_eq!(codira_process_kill(child.handle), 0);
        // Killing from another thread while this one waits.
        let child2 = spawn("sleep", &["30"], &[], 0, "", NULL_ALL);
        let h2 = child2.handle;
        let waiter = std::thread::spawn(move || codira_process_wait(h2));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(codira_process_kill(h2), 0);
        assert_eq!(waiter.join().unwrap(), 256 + 9);
        assert_eq!(codira_process_wait(child.handle), 256 + 9);
        // try_wait after the end returns the status and spends the handle.
        let quick = spawn("sh", &["-c", "exit 5"], &[], 0, "", NULL_ALL);
        let mut status = PROC_RUNNING;
        for _ in 0..200 {
            status = codira_process_try_wait(quick.handle);
            if status != PROC_RUNNING {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(status, 5);
        assert_eq!(
            codira_process_try_wait(quick.handle),
            i64::from(PROC_ERR_BAD_HANDLE)
        );
        let detached = spawn("true", &[], &[], 0, "", NULL_ALL);
        assert_eq!(codira_process_free(detached.handle), 0);
        assert_eq!(codira_process_free(detached.handle), PROC_ERR_BAD_HANDLE);
    }
}
