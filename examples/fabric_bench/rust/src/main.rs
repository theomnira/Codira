//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: November 6, 2026
//!
//! Functionality:
//! - The Rust programs of the task benchmarks, printing the same `name
//!   nanoseconds check` lines as the Codira host. The thread count comes from
//!   `RAYON_NUM_THREADS` (also the tokio runtime's worker count).

use std::time::Instant;

use rayon::prelude::*;

fn mix(i: i64) -> i64 {
    let mut x = i.wrapping_mul(2654435761).wrapping_add(1);
    x ^= x >> 13;
    x = x.wrapping_mul(1274126177);
    x ^ (x >> 16)
}

fn burn(seed: i64, iterations: i64) -> i64 {
    let mut x = seed * 2 + 1;
    for _ in 0..iterations {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    x
}

/// `n` tasks spawned into one scope, each returning its index into a slot,
/// summed after the join (Codira's `group` of `ident`).
fn spawn_join(n: i64) -> i64 {
    let mut slots = vec![0i64; n as usize];
    rayon::scope(|s| {
        for (i, slot) in slots.iter_mut().enumerate() {
            s.spawn(move |_| *slot = std::hint::black_box(i as i64));
        }
    });
    slots.iter().sum()
}

fn fan_out_map(n: i64) -> i64 {
    let all: Vec<i64> = (0..n).into_par_iter().map(mix).collect();
    all.iter()
        .enumerate()
        .fold(0i64, |check, (i, x)| check ^ (x.wrapping_add(i as i64)))
}

fn pipeline(n: i64) -> i64 {
    let (tx, rx) = crossbeam_channel::bounded::<i64>(64);
    let producer = std::thread::spawn(move || {
        for i in 0..n {
            tx.send(i).unwrap();
        }
    });
    let total = (0..n).map(|_| rx.recv().unwrap()).sum();
    producer.join().unwrap();
    total
}

fn compute(tasks: i64, iterations: i64) -> i64 {
    (0..tasks)
        .into_par_iter()
        .map(|t| burn(t, iterations))
        .reduce(|| 0, i64::wrapping_add)
}

/// Producer/consumer with strings: a thread sends `item-<i>` over a
/// crossbeam bounded channel of capacity 64.
fn strings_pipeline(n: i64) -> i64 {
    let (tx, rx) = crossbeam_channel::bounded::<String>(64);
    let producer = std::thread::spawn(move || {
        for i in 0..n {
            tx.send(format!("item-{i}")).unwrap();
        }
    });
    let total = (0..n).map(|_| rx.recv().unwrap().len() as i64).sum();
    producer.join().unwrap();
    total
}

/// The same with tokio: a task sends over a bounded `mpsc` channel of
/// capacity 64 on the multi-threaded runtime (`RAYON_NUM_THREADS` workers).
fn strings_pipeline_tokio(runtime: &tokio::runtime::Runtime, n: i64) -> i64 {
    runtime.block_on(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
        let producer = tokio::spawn(async move {
            for i in 0..n {
                tx.send(format!("item-{i}")).await.unwrap();
            }
        });
        let mut total = 0i64;
        for _ in 0..n {
            total += rx.recv().await.unwrap().len() as i64;
        }
        producer.await.unwrap();
        total
    })
}

fn fold(parts: &[Vec<i64>]) -> i64 {
    parts
        .iter()
        .flatten()
        .enumerate()
        .fold(0i64, |check, (i, x)| check ^ x.wrapping_add(i as i64))
}

/// Fan-out/fan-in returning arrays: `tasks` rayon tasks each return a
/// `Vec` of `per_task` values.
fn fan_in_arrays(tasks: i64, per_task: i64) -> i64 {
    let parts: Vec<Vec<i64>> = (0..tasks)
        .into_par_iter()
        .map(|t| (0..per_task).map(|k| mix(t * per_task + k)).collect())
        .collect();
    fold(&parts)
}

/// An object: boxed, as a Codira class instance is on its heap.
struct Particle {
    id: i64,
    a: i64,
    b: i64,
}

fn score(p: &Particle) -> i64 {
    mix(p.a ^ (p.b * 31)).wrapping_add(p.id)
}

/// Parallel map over `n` heap objects in `chunks` rayon tasks, `rounds`
/// times over objects built once.
fn par_map_objects(n: i64, chunks: i64, rounds: i64) -> i64 {
    let ps: Vec<Box<Particle>> = (0..n)
        .map(|i| {
            Box::new(Particle {
                id: i,
                a: i * 7 + 3,
                b: i % 1000,
            })
        })
        .collect();
    let mut total = 0i64;
    for _ in 0..rounds {
        let parts: Vec<Vec<i64>> = (0..chunks)
            .into_par_iter()
            .map(|c| {
                let (lo, hi) = ((n * c / chunks) as usize, (n * (c + 1) / chunks) as usize);
                ps[lo..hi].iter().map(|p| score(p)).collect()
            })
            .collect();
        total = total.wrapping_mul(31).wrapping_add(fold(&parts));
    }
    total
}

/// A job, boxed as a Codira object is, moved through two stages over
/// crossbeam bounded channels of capacity 64 (one thread per stage).
struct Job {
    id: i64,
    acc: i64,
}

fn object_pipeline(n: i64) -> i64 {
    let (tx_a, rx_a) = crossbeam_channel::bounded::<Box<Job>>(64);
    let (tx_b, rx_b) = crossbeam_channel::bounded::<Box<Job>>(64);
    let (tx_c, rx_c) = crossbeam_channel::bounded::<Box<Job>>(64);
    let source = std::thread::spawn(move || {
        for i in 0..n {
            tx_a.send(Box::new(Job { id: i, acc: 0 })).unwrap();
        }
    });
    let stage = |from: crossbeam_channel::Receiver<Box<Job>>,
                 to: crossbeam_channel::Sender<Box<Job>>,
                 factor: i64| {
        std::thread::spawn(move || {
            for _ in 0..n {
                let mut j = from.recv().unwrap();
                j.acc = j.acc.wrapping_mul(factor).wrapping_add(mix(j.id));
                to.send(j).unwrap();
            }
        })
    };
    let s1 = stage(rx_a, tx_b, 3);
    let s2 = stage(rx_b, tx_c, 5);
    let mut check = 0i64;
    for _ in 0..n {
        let j = rx_c.recv().unwrap();
        check ^= j.acc.wrapping_add(j.id);
    }
    source.join().unwrap();
    s1.join().unwrap();
    s2.join().unwrap();
    check
}

/// Arrays built by the spawner and moved into rayon tasks that sum them.
fn move_arrays(tasks: i64, per_task: i64) -> i64 {
    let mut sums = vec![0i64; tasks as usize];
    rayon::scope(|s| {
        for (t, slot) in sums.iter_mut().enumerate() {
            let t = t as i64;
            let xs: Vec<i64> = (0..per_task).map(|k| mix(t * per_task + k)).collect();
            s.spawn(move |_| *slot = xs.iter().fold(0i64, |a, x| a.wrapping_add(*x)));
        }
    });
    sums.iter()
        .fold(0i64, |c, s| c.wrapping_mul(31).wrapping_add(*s))
}

fn main() {
    let time = |name: &str, f: &dyn Fn() -> i64| {
        f();
        let start = Instant::now();
        let check = f();
        println!("{name} {} {check}", start.elapsed().as_nanos());
    };
    time("spawn_join_100k", &|| spawn_join(100_000));
    time("fan_out_map_1m", &|| fan_out_map(1_000_000));
    time("pipeline_1m", &|| pipeline(1_000_000));
    time("compute_64x4m", &|| compute(64, 4_000_000));
    time("strings_pipeline_1m", &|| strings_pipeline(1_000_000));
    time("fan_in_arrays_64x16k", &|| fan_in_arrays(64, 16_384));
    time("par_map_objects_1m_x10", &|| {
        par_map_objects(1_000_000, 64, 10)
    });
    time("build_objects_1m", &|| par_map_objects(1_000_000, 64, 0));
    time("object_pipeline_200k", &|| object_pipeline(200_000));
    time("move_arrays_64x16k", &|| move_arrays(64, 16_384));
    let workers = std::env::var("RAYON_NUM_THREADS")
        .ok()
        .and_then(|w| w.parse().ok())
        .unwrap_or(4);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .build()
        .unwrap();
    time("strings_pipeline_1m_tokio", &|| {
        strings_pipeline_tokio(&runtime, 1_000_000)
    });
}
