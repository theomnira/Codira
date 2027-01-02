//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Alarms for fibers waiting with a deadline (`select` with `after`). A
//!   thread waits on a condition variable until its own deadline; a suspended
//!   fiber has no thread to do that, so one timer thread, started with the
//!   first alarm, rings on its behalf.
//!
//! An alarm is removed as soon as its wait is over, so a loop that selects
//! with a long timeout and keeps receiving does not pile them up.

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Instant,
};

use parking_lot::{Condvar, Mutex};

type Ring = Box<dyn FnOnce() + Send>;

/// The alarms not yet rung, soonest first. The number tells apart two with
/// the same deadline.
#[derive(Default)]
struct Timer {
    alarms: Mutex<Alarms>,
    changed: Condvar,
}

#[derive(Default)]
struct Alarms {
    pending: BTreeMap<(Instant, u64), Ring>,
    /// When the timer thread wakes by itself; `None` while it waits for the
    /// first alarm.
    until: Option<Instant>,
}

fn timer() -> &'static Timer {
    static TIMER: OnceLock<&'static Timer> = OnceLock::new();
    TIMER.get_or_init(|| {
        let timer: &'static Timer = Box::leak(Box::default());
        std::thread::Builder::new()
            .name("codira-timer".to_string())
            .spawn(move || run(timer))
            .unwrap_or_else(|e| super::fatal(&format!("could not start the timer thread: {e}")));
        timer
    })
}

fn run(timer: &Timer) {
    let mut alarms = timer.alarms.lock();
    loop {
        let Some(&key) = alarms.pending.keys().next() else {
            alarms.until = None;
            timer.changed.wait(&mut alarms);
            continue;
        };
        if Instant::now() < key.0 {
            // A sooner alarm set meanwhile wakes this: look again either way.
            alarms.until = Some(key.0);
            let _ = timer.changed.wait_until(&mut alarms, key.0);
            continue;
        }
        if let Some(ring) = alarms.pending.remove(&key) {
            // Unlocked: ringing takes the waiter's lock.
            parking_lot::MutexGuard::unlocked(&mut alarms, ring);
        }
    }
}

/// A pending alarm. Dropping it cancels it, if it has not rung.
pub(super) struct Alarm {
    key: (Instant, u64),
}

impl Alarm {
    /// Calls `ring` on the timer thread once `deadline` has passed.
    pub(super) fn at(deadline: Instant, ring: impl FnOnce() + Send + 'static) -> Alarm {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let key = (deadline, NEXT.fetch_add(1, Ordering::Relaxed));
        let timer = timer();
        let mut alarms = timer.alarms.lock();
        alarms.pending.insert(key, Box::new(ring));
        if alarms.until.is_none_or(|until| deadline < until) {
            timer.changed.notify_one();
        }
        Alarm { key }
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        timer().alarms.lock().pending.remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::*;

    #[test]
    fn alarms_ring_in_deadline_order() {
        let (rang, heard) = mpsc::channel();
        let now = Instant::now();
        let alarms: Vec<Alarm> = [30, 10, 20]
            .into_iter()
            .map(|millis| {
                let rang = rang.clone();
                Alarm::at(now + Duration::from_millis(millis), move || {
                    rang.send(millis).expect("the test listens");
                })
            })
            .collect();
        for expected in [10, 20, 30] {
            let millis = heard
                .recv_timeout(Duration::from_secs(10))
                .expect("an alarm rings");
            assert_eq!(millis, expected);
        }
        assert!(now.elapsed() >= Duration::from_millis(30));
        drop(alarms);
    }

    #[test]
    fn a_dropped_alarm_does_not_ring() {
        let (rang, heard) = mpsc::channel();
        let later = rang.clone();
        let cancelled = Alarm::at(Instant::now() + Duration::from_millis(20), move || {
            rang.send("cancelled").expect("the test listens");
        });
        drop(cancelled);
        let _kept = Alarm::at(Instant::now() + Duration::from_millis(60), move || {
            later.send("kept").expect("the test listens");
        });
        assert_eq!(heard.recv_timeout(Duration::from_secs(10)), Ok("kept"));
    }
}
