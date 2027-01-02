//! Copyright (c) 2027 Omnira CJSC. All rights reserved.
//! Author: Tunjay Akbarli
//! Date: January 2, 2027
//!
//! Functionality:
//! - The I/O reactor of fiber mode. A fiber whose socket call would block
//!   registers the socket here and suspends. An idle worker waits in
//!   `epoll_wait` for every registered socket and readies the fibers whose
//!   socket became readable or writable, which it then runs itself; busy
//!   workers look without waiting when their queue empties. A call that need
//!   not wait never comes here, and no call is handed to another thread.
//! - The worker that was waiting may leave to run a long computation while the
//!   others sleep elsewhere, so a monitor thread looks at the sockets when no
//!   one has for [`UNWATCHED`].
//!
//! Sockets are registered edge-triggered, for both directions, the first time
//! a fiber waits on one. A waiter makes its call, and only if that would block
//! does it wait: an edge that arrived in between has set the direction's flag,
//! so the waiter does not sleep through it. A flag left over from an earlier
//! edge costs one more call.

use std::{
    collections::HashMap,
    io,
    os::fd::RawFd,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, OnceLock, Weak,
    },
    thread::Thread,
    time::{Duration, Instant},
};

use parking_lot::Mutex;

use super::{fiber::WaitQueue, timer::Alarm};

/// The token of the descriptor that ends a wait (`wake_poller`).
const WAKE: u64 = u64::MAX;

/// Sockets registered now: with none, no worker has anything to poll.
static REGISTERED: AtomicUsize = AtomicUsize::new(0);

/// A worker is waiting in [`poll`].
static WAITING: AtomicBool = AtomicBool::new(false);

/// Set by every [`poll`], cleared by the monitor: whether anyone has looked.
static LOOKED: AtomicBool = AtomicBool::new(false);

/// How long a ready socket can go unnoticed while every worker that could
/// notice is busy.
const UNWATCHED: Duration = Duration::from_millis(10);

static MONITOR: OnceLock<Thread> = OnceLock::new();

fn monitor() {
    loop {
        if REGISTERED.load(Ordering::SeqCst) == 0 {
            // `Source::register` unparks.
            std::thread::park();
            continue;
        }
        std::thread::sleep(UNWATCHED);
        if !LOOKED.swap(false, Ordering::SeqCst) && !WAITING.load(Ordering::SeqCst) {
            poll(false);
        }
    }
}

/// The direction a caller waits for.
#[derive(Clone, Copy)]
pub(crate) enum Interest {
    Read = 0,
    Write = 1,
}

struct Reactor {
    epoll: RawFd,
    /// An `eventfd`, level-triggered: written to end a worker's wait.
    wake: RawFd,
    /// The registered sockets, by the token their events carry.
    sources: Mutex<HashMap<u64, Weak<Source>>>,
}

/// The process's reactor, made by the first registration. `None` when the
/// system gives no `epoll` instance.
fn reactor() -> Option<&'static Reactor> {
    static REACTOR: OnceLock<Option<&'static Reactor>> = OnceLock::new();
    *REACTOR.get_or_init(|| {
        // SAFETY: creates a descriptor this module keeps for good.
        let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll < 0 {
            return None;
        }
        // SAFETY: as above.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: WAKE,
        };
        // SAFETY: both descriptors are open, and `event` is valid.
        if wake < 0 || unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, wake, &mut event) } != 0
        {
            return None;
        }
        let monitor = std::thread::Builder::new()
            .name("codira-net".to_string())
            .spawn(monitor)
            .ok()?;
        let _ = MONITOR.set(monitor.thread().clone());
        Some(Box::leak(Box::new(Reactor {
            epoll,
            wake,
            sources: Mutex::new(HashMap::new()),
        })))
    })
}

/// Whether any socket is registered.
pub(super) fn active() -> bool {
    REGISTERED.load(Ordering::SeqCst) > 0
}

/// Ends the wait of the worker in [`poll`], or the next one.
pub(super) fn wake_poller() {
    if let Some(reactor) = reactor() {
        let one = 1u64;
        // SAFETY: writing 8 bytes to an `eventfd`; if its count is full, the
        // poller is already due to wake.
        unsafe { libc::write(reactor.wake, std::ptr::from_ref(&one).cast(), 8) };
    }
}

/// Readies the fibers whose sockets have become ready. With `wait`, sleeps
/// until there is an event or [`wake_poller`] is called; only one thread at a
/// time may wait (the scheduler sees to that).
pub(super) fn poll(wait: bool) {
    let Some(reactor) = reactor() else {
        return;
    };
    LOOKED.store(true, Ordering::SeqCst);
    WAITING.fetch_or(wait, Ordering::SeqCst);
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 128];
    // SAFETY: `events` has room for the count given.
    let count = unsafe {
        libc::epoll_wait(
            reactor.epoll,
            events.as_mut_ptr(),
            events.len() as libc::c_int,
            if wait { -1 } else { 0 },
        )
    };
    if wait {
        WAITING.store(false, Ordering::SeqCst);
    }
    let Ok(count) = usize::try_from(count) else {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return;
        }
        super::fatal(&format!("the I/O reactor could not wait: {error}"));
    };
    for event in &events[..count] {
        let (token, flags) = (event.u64, event.events);
        if token == WAKE {
            // Only the waiter takes the wake-up: one taken by a thread that
            // was just looking would leave the waiter asleep.
            if wait {
                let mut count = 0u64;
                // SAFETY: reading 8 bytes from a non-blocking `eventfd`.
                unsafe { libc::read(reactor.wake, std::ptr::from_mut(&mut count).cast(), 8) };
            }
            continue;
        }
        // The lock is released before the source is used: dropping the last
        // reference to it takes the lock again.
        let source = reactor.sources.lock().get(&token).and_then(Weak::upgrade);
        if let Some(source) = source {
            source.ready(flags);
        }
    }
}

/// One registered socket.
pub(crate) struct Source {
    fd: RawFd,
    token: u64,
    /// Whether an edge has arrived for each direction since its last waiter
    /// looked.
    ready: Mutex<[bool; 2]>,
    waiters: [WaitQueue; 2],
}

impl Source {
    /// Registers `fd`, which must stay open for as long as the source lives.
    pub(crate) fn register(fd: RawFd) -> Option<Arc<Source>> {
        static TOKENS: AtomicU64 = AtomicU64::new(0);
        let reactor = reactor()?;
        let source = Arc::new(Source {
            fd,
            token: TOKENS.fetch_add(1, Ordering::Relaxed),
            ready: Mutex::new([false; 2]),
            waiters: [WaitQueue::new(), WaitQueue::new()],
        });
        reactor
            .sources
            .lock()
            .insert(source.token, Arc::downgrade(&source));
        let mut event = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLRDHUP | libc::EPOLLET) as u32,
            u64: source.token,
        };
        // SAFETY: both descriptors are open, and `event` is valid.
        let added =
            unsafe { libc::epoll_ctl(reactor.epoll, libc::EPOLL_CTL_ADD, fd, &mut event) } == 0;
        if !added {
            reactor.sources.lock().remove(&source.token);
            return None;
        }
        REGISTERED.fetch_add(1, Ordering::SeqCst);
        if let Some(monitor) = MONITOR.get() {
            monitor.unpark();
        }
        Some(source)
    }

    /// Wakes the waiters the events concern. A hang-up or an error concerns
    /// both directions: the next call reports it.
    fn ready(&self, flags: u32) {
        let failed = (libc::EPOLLHUP | libc::EPOLLERR) as u32;
        let read = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32 | failed;
        let write = libc::EPOLLOUT as u32 | failed;
        let mut ready = self.ready.lock();
        for (interest, mask) in [(Interest::Read, read), (Interest::Write, write)] {
            if flags & mask != 0 {
                ready[interest as usize] = true;
                self.waiters[interest as usize].notify_all();
            }
        }
    }

    /// Suspends the caller until `interest` is ready. Returns `false` if
    /// `deadline` passes first.
    pub(crate) fn wait(self: &Arc<Self>, interest: Interest, deadline: Option<Instant>) -> bool {
        let side = interest as usize;
        let _alarm = deadline.map(|deadline| {
            let source = Arc::clone(self);
            Alarm::at(deadline, move || {
                let _ready = source.ready.lock();
                source.waiters[side].notify_all();
            })
        });
        let mut ready = self.ready.lock();
        loop {
            if std::mem::take(&mut ready[side]) {
                return true;
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return false;
            }
            self.waiters[side].wait(&mut ready);
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let Some(reactor) = reactor() else {
            return;
        };
        // A source that was never added was not counted.
        let added = reactor.sources.lock().remove(&self.token).is_some();
        if !added {
            return;
        }
        REGISTERED.fetch_sub(1, Ordering::SeqCst);
        // SAFETY: the descriptor is still open (`register`); a removal
        // ignores the event argument.
        unsafe {
            libc::epoll_ctl(
                reactor.epoll,
                libc::EPOLL_CTL_DEL,
                self.fd,
                std::ptr::null_mut(),
            )
        };
    }
}
