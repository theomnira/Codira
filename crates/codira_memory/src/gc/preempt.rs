//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: November 6, 2026
//!
//! Functionality:
//! - Asynchronous preemption of compiled code for a stop: a collector that has
//!   waited more than [`PREEMPT_AFTER`] for a running thread sends it `SIGURG`;
//!   the handler parks the thread if the signal interrupted code of a loaded
//!   Codira library, and does nothing otherwise.
//!
//! # Why
//!
//! Loops nothing bounds poll on their back-edges, but calls do not: a poll
//! at every function entry cost recursive integer code such as `fib` 30% or
//! more (its body is a few cycles per call). Recursion that neither
//! allocates nor loops would then hold up a collection until it returned.
//! Instead the collector interrupts such a thread, as Go does since 1.14.
//!
//! # Why parking in the handler is safe
//!
//! - The handler parks only when the interrupted instruction is inside the
//!   executable segments of a loaded Codira library. Compiled code never holds
//!   a runtime lock (it takes locks only inside calls into the runtime, whose
//!   code is not in those segments), so the locks parking takes cannot be held
//!   by the interrupted code.
//! - The thread parks as at a poll: its whole stack is scanned conservatively,
//!   the signal frame with every register of the interrupted code included (the
//!   handler runs on the thread's own stack; it is installed without
//!   `SA_ONSTACK`). Frame records may be half built at an arbitrary
//!   instruction; the scan validates what it reads from them, and skips nothing
//!   in a thread parked this way.
//! - Code of a library that also links C code (native bitcode) is in the same
//!   segments; such code that holds a lock of its own while being interrupted
//!   only waits longer, since the collector does not need it.
//!
//! Only on Linux (x86-64 and AArch64), where the interrupted instruction can
//! be read from the signal context. Elsewhere nothing is interrupted, and
//! recursion without loops or allocations holds up a collection.
//!
//! # A host that uses the signal itself
//!
//! `SIGURG` is also what Go's runtime preempts goroutines with, and a host
//! may have its own use for it. The signal is therefore a setting, not a
//! constant:
//!
//! - `CODIRA_PREEMPT_SIGNAL`, read when the first library is loaded: `off`
//!   (also `none`, `0`) turns preemption off; a signal name (`SIGURG`, `USR2`,
//!   `RTMIN+3`) or number moves it there.
//! - [`set_signal`], and `codira_set_preemption_signal` in the C API, do the
//!   same at any time before or after the first library is loaded.
//!
//! With preemption off a collection (and a reload) waits for a running
//! thread to reach a poll or an allocation: a counted loop or recursion
//! without allocation holds it up until it returns. When a handler for the
//! chosen signal is already installed, ours calls it for every signal it
//! does not own (one that did not interrupt Codira code), so the host keeps
//! receiving its own. A host that installs its handler *after* the first
//! library is loaded replaces ours, and preemption stops until
//! [`set_signal`] installs it again.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

/// The signal that preempts a thread, or 0 when preemption is off.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Whether `SIGNAL` was chosen (by the environment or [`set_signal`]); until
/// then it is read from the environment when the first library loads.
static CONFIGURED: std::sync::Once = std::sync::Once::new();

/// The signal preemption uses now: 0 when it is off.
pub fn signal() -> i32 {
    CONFIGURED.call_once(initialize_from_environment);
    SIGNAL.load(Ordering::SeqCst)
}

fn initialize_from_environment() {
    let setting = std::env::var("CODIRA_PREEMPT_SIGNAL").ok();
    let value = match setting.as_deref().map(parse_signal) {
        None => default_signal(),
        Some(Ok(value)) => value,
        Some(Err(message)) => {
            eprintln!("codira: ignoring CODIRA_PREEMPT_SIGNAL: {message}");
            default_signal()
        }
    };
    SIGNAL.store(value, Ordering::SeqCst);
}

fn default_signal() -> i32 {
    #[cfg(target_os = "linux")]
    {
        libc::SIGURG
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Parses a setting of `CODIRA_PREEMPT_SIGNAL`: `off`/`none`/`0`, a signal
/// number, or a name with or without the `SIG` prefix (`SIGURG`, `usr1`,
/// `RTMIN+2`). Returns the signal, 0 for off.
pub fn parse_signal(text: &str) -> Result<i32, String> {
    let lower = text.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none" | "disabled" | "0" | "") {
        return Ok(0);
    }
    #[cfg(target_os = "linux")]
    {
        let name = lower.strip_prefix("sig").unwrap_or(&lower);
        let signal = match name {
            "urg" => libc::SIGURG,
            "usr1" => libc::SIGUSR1,
            "usr2" => libc::SIGUSR2,
            "io" | "poll" => libc::SIGIO,
            "prof" => libc::SIGPROF,
            "winch" => libc::SIGWINCH,
            other => {
                if let Some(offset) = other.strip_prefix("rtmin+") {
                    let offset: i32 = offset
                        .parse()
                        .map_err(|_| format!("`{text}` is not a signal"))?;
                    libc::SIGRTMIN() + offset
                } else {
                    other
                        .parse()
                        .map_err(|_| format!("`{text}` is not a signal"))?
                }
            }
        };
        validate(signal)?;
        Ok(signal)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!("`{text}`: preemption signals exist on Linux only"))
    }
}

/// Whether `signal` can carry preemption: any catchable signal the
/// kernel knows, which is every signal but `SIGKILL` and `SIGSTOP`. 0 (off)
/// is always valid.
pub fn validate(signal: i32) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if signal == 0 {
            return Ok(());
        }
        if signal < 0 || signal > libc::SIGRTMAX() {
            return Err(format!("{signal} is not a signal number"));
        }
        if signal == libc::SIGKILL || signal == libc::SIGSTOP {
            return Err(format!("signal {signal} cannot be caught"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        if signal == 0 {
            Ok(())
        } else {
            Err("preemption signals exist on Linux only".to_string())
        }
    }
}

/// Chooses the signal preemption uses; 0 turns preemption off. Takes
/// effect at once for threads that are interrupted from now on. If a library
/// is already loaded the handler is moved to the new signal (and the old
/// signal gets back the handler it had); otherwise it is installed when the
/// first one loads.
pub fn set_signal(signal: i32) -> Result<(), String> {
    validate(signal)?;
    CONFIGURED.call_once(|| {});
    imp::reconfigure(signal)
}

/// How long a stop waits for a running thread before interrupting it.
pub(crate) const PREEMPT_AFTER: std::time::Duration = std::time::Duration::from_millis(1);

/// Executable ranges of loaded libraries: `[lo, hi)` pairs, `0, 0` when
/// free. Fixed-size and lock-free, because the signal handler reads it.
const SLOTS: usize = 512;

#[allow(clippy::declare_interior_mutable_const)]
const FREE: AtomicUsize = AtomicUsize::new(0);
static LOWS: [AtomicUsize; SLOTS] = [FREE; SLOTS];
static HIGHS: [AtomicUsize; SLOTS] = [FREE; SLOTS];

/// What the handler calls first when it interrupted compiled code, or 0.
static INTERRUPT_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Has the signal handler call `hook` when it interrupted compiled Codira
/// code, before it parks. The hook runs in the signal handler, on the
/// interrupted thread, and may leave by `siglongjmp`: compiled code holds no
/// runtime lock.
pub fn set_interrupt_hook(hook: fn()) {
    INTERRUPT_HOOK.store(hook as usize, Ordering::SeqCst);
}

/// Returns true if `pc` is in the code of a loaded Codira library.
// Only the Linux signal handler interrupts compiled code.
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    allow(dead_code)
)]
pub fn in_codira_code(pc: usize) -> bool {
    (0..SLOTS).any(|slot| {
        let hi = HIGHS[slot].load(Ordering::Acquire);
        hi != 0 && pc < hi && pc >= LOWS[slot].load(Ordering::Acquire)
    })
}

/// The slots of one library's code ranges; frees them when dropped.
#[derive(Debug, Default)]
pub(crate) struct CodeRanges(Vec<usize>);

impl Drop for CodeRanges {
    fn drop(&mut self) {
        for &slot in &self.0 {
            HIGHS[slot].store(0, Ordering::Release);
            LOWS[slot].store(0, Ordering::Release);
        }
    }
}

/// Serializes registration (the handler only reads).
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    allow(dead_code)
)]
static REGISTER: parking_lot::Mutex<()> = parking_lot::const_mutex(());

#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    allow(dead_code)
)]
fn register_range(lo: usize, hi: usize, ranges: &mut CodeRanges) {
    let _register = REGISTER.lock();
    if let Some(slot) = (0..SLOTS).find(|&slot| HIGHS[slot].load(Ordering::Acquire) == 0) {
        LOWS[slot].store(lo, Ordering::Release);
        HIGHS[slot].store(hi, Ordering::Release);
        ranges.0.push(slot);
    }
    // Out of slots: that library's code is just never interrupted.
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod imp {
    use std::sync::atomic::{AtomicPtr, Ordering};

    use super::{in_codira_code, register_range, signal, CodeRanges, SIGNAL};

    /// Whether a handler has been installed (for the signal in `SIGNAL`).
    static INSTALLED: parking_lot::Mutex<bool> = parking_lot::const_mutex(false);

    /// What was installed for the signal before ours, which the handler
    /// passes the signals that are not its own to. Leaked on purpose: the
    /// handler may be running on another thread when it is replaced.
    static PREVIOUS: AtomicPtr<libc::sigaction> = AtomicPtr::new(std::ptr::null_mut());

    /// Registers the executable segments of the loaded object that contains
    /// `address` (a library's poll byte), and installs the handler.
    pub(crate) fn register_library_of(address: usize) -> CodeRanges {
        struct Search {
            address: usize,
            ranges: Vec<(usize, usize)>,
        }
        unsafe extern "C" fn visit(
            info: *mut libc::dl_phdr_info,
            _size: libc::size_t,
            data: *mut libc::c_void,
        ) -> libc::c_int {
            let search = &mut *data.cast::<Search>();
            let info = &*info;
            let base = info.dlpi_addr as usize;
            let headers = std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum));
            let contains = headers.iter().any(|h| {
                h.p_type == libc::PT_LOAD && {
                    let lo = base + h.p_vaddr as usize;
                    search.address >= lo && search.address < lo + h.p_memsz as usize
                }
            });
            if !contains {
                return 0;
            }
            for h in headers {
                if h.p_type == libc::PT_LOAD && h.p_flags & libc::PF_X != 0 {
                    let lo = base + h.p_vaddr as usize;
                    search.ranges.push((lo, lo + h.p_memsz as usize));
                }
            }
            1
        }
        let mut search = Search {
            address,
            ranges: Vec::new(),
        };
        // Safety: the callback only reads the program headers it is given.
        unsafe {
            libc::dl_iterate_phdr(Some(visit), std::ptr::addr_of_mut!(search).cast());
        }
        let mut ranges = CodeRanges::default();
        for (lo, hi) in search.ranges {
            register_range(lo, hi, &mut ranges);
        }
        install();
        ranges
    }

    /// Installs the handler for the chosen signal, once, unless preemption is
    /// off.
    fn install() {
        let mut installed = INSTALLED.lock();
        let chosen = signal();
        if *installed || chosen == 0 {
            return;
        }
        install_for(chosen);
        *installed = true;
    }

    /// Keeps a record of a handler that was chained to. The signal handler may
    /// still be reading one it loaded just before it was replaced, so none is
    /// ever freed.
    fn retire(record: *mut libc::sigaction) {
        // Boxed so that growing the list never moves a record a handler may
        // still be reading.
        #[allow(clippy::vec_box)]
        static RETIRED: parking_lot::Mutex<Vec<Box<libc::sigaction>>> =
            parking_lot::const_mutex(Vec::new());
        if !record.is_null() {
            // Safety: it came from `Box::into_raw`, and `PREVIOUS` no longer
            // holds it, so it is retired once.
            RETIRED.lock().push(unsafe { Box::from_raw(record) });
        }
    }

    fn install_for(signal: i32) {
        // Safety: a plain `sigaction` with a handler that only reads
        // atomics and the signal context before deciding to park.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let mut previous: Box<libc::sigaction> = Box::new(std::mem::zeroed());
            libc::sigaction(signal, &action, &mut *previous);
            // Do not chain to ourselves (installing twice) or to the default.
            let ours = previous.sa_sigaction == handler as *const () as usize;
            let chain = !ours && previous.sa_sigaction != libc::SIG_DFL;
            let replaced = PREVIOUS.swap(
                if chain {
                    Box::into_raw(previous)
                } else {
                    std::ptr::null_mut()
                },
                Ordering::SeqCst,
            );
            retire(replaced);
        }
    }

    /// Moves the handler to `new` (0: removes it).
    pub(crate) fn reconfigure(new: i32) -> Result<(), String> {
        let mut installed = INSTALLED.lock();
        let old = SIGNAL.swap(new, Ordering::SeqCst);
        if old == new {
            return Ok(());
        }
        if *installed {
            // Safety: puts back what `install_for` replaced.
            unsafe {
                let previous = PREVIOUS.swap(std::ptr::null_mut(), Ordering::SeqCst);
                if previous.is_null() {
                    let mut default: libc::sigaction = std::mem::zeroed();
                    default.sa_sigaction = libc::SIG_DFL;
                    libc::sigemptyset(&mut default.sa_mask);
                    libc::sigaction(old, &default, std::ptr::null_mut());
                } else {
                    libc::sigaction(old, previous, std::ptr::null_mut());
                    retire(previous);
                }
            }
            *installed = false;
            if new != 0 {
                install_for(new);
                *installed = true;
            }
        }
        Ok(())
    }

    /// Installs the handler for `signal` as if preemption used it.
    #[cfg(test)]
    pub(crate) fn install_for_test(signal: i32) {
        let mut installed = INSTALLED.lock();
        SIGNAL.store(signal, Ordering::SeqCst);
        install_for(signal);
        *installed = true;
    }

    /// Moves a handler installed by [`install_for_test`] from `old` to `new`.
    #[cfg(test)]
    pub(crate) fn reconfigure_for_test(old: i32, new: i32) {
        SIGNAL.store(old, Ordering::SeqCst);
        reconfigure(new).unwrap();
    }

    extern "C" fn handler(
        signal: libc::c_int,
        info: *mut libc::siginfo_t,
        context: *mut libc::c_void,
    ) {
        // Safety: the kernel passes a valid `ucontext_t`.
        let pc = unsafe { interrupted_pc(&*context.cast::<libc::ucontext_t>()) };
        if in_codira_code(pc) {
            let hook = super::INTERRUPT_HOOK.load(Ordering::SeqCst);
            if hook != 0 {
                // Safety: only `set_interrupt_hook` stores it, from a `fn()`.
                let hook: fn() = unsafe { std::mem::transmute::<usize, fn()>(hook) };
                hook();
            }
            // Keep errno for the interrupted code (parking may set it).
            let errno = unsafe { *libc::__errno_location() };
            crate::gc::safepoint::park_preempted();
            unsafe { *libc::__errno_location() = errno };
            return;
        }
        // Not ours: the host's handler for the same signal, if it had one.
        let previous = PREVIOUS.load(Ordering::SeqCst);
        if previous.is_null() {
            return;
        }
        // Safety: `previous` was filled in by `sigaction` and is never freed.
        unsafe {
            let previous = &*previous;
            if previous.sa_sigaction == libc::SIG_IGN {
                return;
            }
            if previous.sa_flags & libc::SA_SIGINFO != 0 {
                let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                    std::mem::transmute(previous.sa_sigaction);
                f(signal, info, context);
            } else {
                let f: extern "C" fn(libc::c_int) = std::mem::transmute(previous.sa_sigaction);
                f(signal);
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn interrupted_pc(context: &libc::ucontext_t) -> usize {
        context.uc_mcontext.gregs[libc::REG_RIP as usize] as usize
    }

    #[cfg(target_arch = "aarch64")]
    fn interrupted_pc(context: &libc::ucontext_t) -> usize {
        context.uc_mcontext.pc as usize
    }

    /// The calling thread's handle, for [`interrupt`].
    pub fn current_thread() -> usize {
        // Safety: always callable.
        unsafe { libc::pthread_self() as usize }
    }

    /// Sends the preemption signal to `thread` (a [`current_thread`] of a
    /// registered, so still alive, thread).
    pub fn interrupt(thread: usize) {
        let signal = SIGNAL.load(Ordering::SeqCst);
        if thread != 0 && signal != 0 {
            // Safety: the thread is alive (it is registered).
            unsafe { libc::pthread_kill(thread as libc::pthread_t, signal) };
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod imp {
    use super::CodeRanges;

    pub(crate) fn register_library_of(_address: usize) -> CodeRanges {
        CodeRanges::default()
    }

    pub fn current_thread() -> usize {
        0
    }

    pub fn interrupt(_thread: usize) {}

    pub(crate) fn reconfigure(new: i32) -> Result<(), String> {
        if new == 0 {
            Ok(())
        } else {
            Err("preemption exists on Linux (x86-64, AArch64) only".to_string())
        }
    }
}

pub(crate) use imp::register_library_of;
pub use imp::{current_thread, interrupt};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_are_parsed_by_name_and_number() {
        assert_eq!(parse_signal("off"), Ok(0));
        assert_eq!(parse_signal("none"), Ok(0));
        assert_eq!(parse_signal("0"), Ok(0));
        #[cfg(target_os = "linux")]
        {
            assert_eq!(parse_signal("SIGURG"), Ok(libc::SIGURG));
            assert_eq!(parse_signal("urg"), Ok(libc::SIGURG));
            assert_eq!(parse_signal(" usr2 "), Ok(libc::SIGUSR2));
            assert_eq!(parse_signal("rtmin+2"), Ok(libc::SIGRTMIN() + 2));
            assert_eq!(parse_signal(&libc::SIGUSR1.to_string()), Ok(libc::SIGUSR1));
            assert!(parse_signal("SIGKILL").is_err());
            assert!(parse_signal("9").is_err());
            assert!(parse_signal("19").is_err(), "SIGSTOP");
            assert!(parse_signal("999").is_err());
            assert!(parse_signal("banana").is_err());
        }
    }

    /// A host's handler for the preemption signal keeps getting the signals
    /// that did not interrupt Codira code, and is put back when preemption
    /// moves to another signal or is turned off.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn the_hosts_handler_for_the_signal_still_runs_and_is_restored() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static HOST_CALLS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn host(_: libc::c_int) {
            HOST_CALLS.fetch_add(1, Ordering::SeqCst);
        }
        let signal = libc::SIGUSR2;
        let other = libc::SIGUSR1;
        // The host's handler first, then preemption on the same signal.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = host as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        super::imp::install_for_test(signal);
        unsafe { libc::raise(signal) };
        assert_eq!(HOST_CALLS.load(Ordering::SeqCst), 1, "chained to the host");
        // Moved away: the host has its signal to itself again.
        super::imp::reconfigure_for_test(signal, other);
        unsafe { libc::raise(signal) };
        assert_eq!(HOST_CALLS.load(Ordering::SeqCst), 2, "restored");
        // Off: the other signal is the default again too.
        super::imp::reconfigure_for_test(other, 0);
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(other, std::ptr::null(), &mut now) };
        assert_eq!(now.sa_sigaction, libc::SIG_DFL);
    }

    #[test]
    fn ranges_register_and_free() {
        let mut ranges = CodeRanges::default();
        register_range(0x1000_0000, 0x1000_1000, &mut ranges);
        assert!(in_codira_code(0x1000_0800));
        assert!(!in_codira_code(0x1000_1000));
        drop(ranges);
        assert!(!in_codira_code(0x1000_0800));
    }
}
