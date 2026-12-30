//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: The big-binary test: generates two huge synthetic images with a known page overlap, packs them with the streaming packer, serves and loads them, and measures peak RSS, wall time, extents, manifest and store size, mapped VMAs, physical sharing and the VMA-budget fallback on a fragmented variant (SPEC S6).

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use capsr_common::{consts::PAGE_SIZE, manifest::Manifest};
use serde_json::{json, Map, Value};

use crate::{
    behaviour::broker_or_record,
    ensure,
    env::{oracle, pack, Env, ImageArg, PackOut},
    genbig::{expected_result, Image, ImageParams, Plan, Spec, RX_VA},
    live::{account, pfns_visible, Live},
    phys::{self, pfn_of},
    proc::{fallback_reasons, fallbacks_of, rep_u64},
    report::{Report, Status, R},
    skip,
};

/// Options of the big-binary test.
#[derive(Clone)]
pub struct Opts {
    /// Bytes of the executable segment of each image.
    pub size: u64,
    pub overlap: f64,
    pub islands: u64,
    /// Budget forced on the main pair to provoke the `vma_budget` fallback.
    pub low_budget: u64,
    /// Size, overlap and islands of the fragmented pair.
    pub frag_size: u64,
    pub frag_overlap: f64,
    pub frag_islands: u64,
    /// `--verify` mode of the loads.
    pub verify: String,
    /// Compare with naive mappings only up to this many bytes per image.
    pub naive_limit: u64,
    pub seed: u64,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            size: 1 << 30,
            overlap: 0.9,
            islands: 8,
            low_budget: 8,
            frag_size: 64 << 20,
            frag_overlap: 0.5,
            frag_islands: 2100,
            verify: "sample".into(),
            naive_limit: 2 << 30,
            seed: 0xc0de_cafe,
        }
    }
}

const LOAD_TIMEOUT: Duration = Duration::from_secs(600);
const WORKLOAD: u64 = 5;

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / 1048576.0)
}

/// Available bytes on the file system holding `dir` (via `df`).
fn avail_bytes(dir: &Path) -> Option<u64> {
    let out = Command::new("df").arg("-Pk").arg(dir).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let kb: u64 = text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    kb.checked_mul(1024)
}

/// A generated, packed pair.
struct Pair {
    plan: Plan,
    imgs: [Image; 2],
    paths: [PathBuf; 2],
    names: [String; 2],
    store: PathBuf,
    manifest: Manifest,
    packed: PackOut,
    gen: Duration,
}

fn generate(
    dir: &Path,
    spec: &Spec,
    tag: &str,
) -> Result<(Plan, [Image; 2], [PathBuf; 2], Duration), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let plan = Plan::new(spec)?;
    let [pa, pb] = ImageParams::pair();
    let imgs = [Image::new(&plan, pa), Image::new(&plan, pb)];
    let paths = [dir.join(format!("{tag}_a.so")), dir.join(format!("{tag}_b.so"))];
    let t = Instant::now();
    for (i, p) in imgs.iter().zip(&paths) {
        i.write_to(p).map_err(|e| format!("write {}: {e}", p.display()))?;
    }
    Ok((plan, imgs, paths, t.elapsed()))
}

fn build_pair(env: &Env, dir: &Path, spec: &Spec, tag: &str) -> Result<Pair, String> {
    let (plan, imgs, paths, gen) = generate(dir, spec, tag)?;
    let [pa, pb] = ImageParams::pair();
    let names = [format!("{tag}_a"), format!("{tag}_b")];
    let args: Vec<ImageArg> = [(&names[0], &paths[0], pa), (&names[1], &paths[1], pb)]
        .iter()
        .map(|(n, p, par)| ImageArg {
            name: (*n).clone(),
            path: (*p).clone(),
            layout_id: u64::from(par.layout_id),
            epoch: par.epoch,
        })
        .collect();
    let store = dir.join(format!("{tag}_store"));
    let packed = pack(env, &store, &args, Duration::from_secs(1800))?;
    let manifest = Manifest::load(&store).map_err(|e| format!("manifest: {e}"))?;
    Ok(Pair {
        plan,
        imgs,
        paths,
        names,
        store,
        manifest,
        packed,
        gen,
    })
}

/// Extents of the executable segment of `image` in the manifest.
fn rx_extents(m: &Manifest, image: &str) -> Result<u64, String> {
    let img = m.image(image).ok_or_else(|| format!("no image {image}"))?;
    let seg = img
        .segments
        .iter()
        .find(|s| s.vaddr == RX_VA)
        .ok_or("no segment at the executable address")?;
    Ok(seg.extents.len() as u64)
}

fn check_oracle(env: &Env, p: &Pair) -> R<String> {
    let [pa, pb] = ImageParams::pair();
    for (i, par) in [pa, pb].iter().enumerate() {
        let o = oracle(env, &p.paths[i], WORKLOAD)?;
        ensure!(
            o.result == expected_result(WORKLOAD),
            "{}: dlopen result {} != generator's {}",
            p.names[i],
            o.result,
            expected_result(WORKLOAD)
        );
        ensure!(
            o.version == u64::from(par.version)
                && o.layout_id == u64::from(par.layout_id)
                && o.epoch == par.epoch,
            "{}: table says version {} layout {} epoch {}",
            p.names[i],
            o.version,
            o.layout_id,
            o.epoch
        );
    }
    Ok("both images are valid ELF for the system loader: plain dlopen finds capsr_entry and returns the generator's result".into())
}

fn check_pack(p: &Pair, m: &mut Map<String, Value>) -> R<String> {
    let pk = &p.packed;
    let n = p.plan.pages;
    let meta_a = p.imgs[0].meta_pages();
    let meta_b = p.imgs[1].meta_pages();
    // Header page and the executable segment are shared; each image has its own metadata page(s).
    let exp_total = 2 + 2 * n + meta_a + meta_b;
    let exp_unique = 1 + n + meta_a + p.plan.diff_pages + meta_b;
    let (total, unique) = (pk.n("total_pages"), pk.n("unique_pages"));
    ensure!(total == exp_total, "total_pages {total} != expected {exp_total}");
    ensure!(
        unique == exp_unique,
        "unique_pages {unique} != expected {exp_unique}"
    );
    let ratio = pk.stats.get("dedup_ratio").and_then(Value::as_f64).unwrap_or(0.0);
    let rss = pk.n("peak_rss_kib");
    let input_kib = (p.imgs[0].file_len() + p.imgs[1].file_len()) / 1024;
    let bound = 16 * 1024 + unique * 200 / 1024;
    ensure!(
        rss <= bound,
        "peak RSS {rss} KiB exceeds the O(unique pages) bound {bound} KiB"
    );
    ensure!(
        rss < input_kib,
        "peak RSS {rss} KiB is not below the input size {input_kib} KiB"
    );
    let eb = rx_extents(&p.manifest, &p.names[1])?;
    let ea = rx_extents(&p.manifest, &p.names[0])?;
    ensure!(ea == 1, "image A executable segment has {ea} extents, expected 1");
    ensure!(
        eb == p.plan.expected_extents_b(),
        "image B executable segment has {eb} extents, expected {} (2 x {} islands + 1)",
        p.plan.expected_extents_b(),
        p.plan.islands
    );
    ensure!(
        pk.store_bytes == unique * (PAGE_SIZE + 32),
        "store is {} bytes, expected {}",
        pk.store_bytes,
        unique * (PAGE_SIZE + 32)
    );
    let extents = pk.n("extents");
    ensure!(
        pk.manifest_bytes <= 8192 + 400 * extents,
        "manifest is {} bytes for {extents} extents: not coalesced",
        pk.manifest_bytes
    );
    m.insert(
        "pack".into(),
        json!({
            "input_bytes": input_kib * 1024, "total_pages": total, "unique_pages": unique,
            "dedup_ratio": ratio, "extents": extents, "extents_rx_a": ea, "extents_rx_b": eb,
            "peak_rss_kib": rss, "wall_ms": pk.wall.as_millis() as u64, "elapsed_ms": pk.n("elapsed_ms"),
            "manifest_bytes": pk.manifest_bytes, "store_bytes": pk.store_bytes,
        }),
    );
    Ok(format!(
        "input {} -> {total} eligible pages, {unique} unique (expected exactly), ratio {ratio:.3}; extents {extents} (A 1, B {eb}); peak RSS {} KiB; {} ms; manifest {} B; store {}",
        mib(input_kib * 1024),
        rss,
        pk.wall.as_millis(),
        pk.manifest_bytes,
        mib(pk.store_bytes)
    ))
}

fn vmas(l: &Live) -> R<u64> {
    let (a, b) = l.range();
    Ok(phys::vmas_in(l.pid(), a, b)?)
}

fn sample_pages(plan: &Plan, seed: u64) -> Vec<u64> {
    let n = plan.pages;
    let mut v = vec![0, 1, n / 2, n - 2, n - 1];
    for r in plan.runs.iter().take(12) {
        for p in [
            r.start.saturating_sub(1),
            r.start,
            r.start + r.len - 1,
            r.start + r.len,
        ] {
            if p < n {
                v.push(p);
            }
        }
    }
    let mut x = seed;
    for _ in 0..48 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        v.push((x >> 33) % n);
    }
    v.sort_unstable();
    v.dedup();
    v
}

fn check_content(p: &Pair, a: &Live, b: &Live) -> R<String> {
    let (pa, pb) = (a.proc()?, b.proc()?);
    if !pa.can_read_mem() {
        skip!("/proc/PID/mem is not readable (ptrace policy)");
    }
    let pages = sample_pages(&p.plan, p.plan.seed);
    let mut want = vec![0u8; PAGE_SIZE as usize];
    for &q in &pages {
        for (l, pr, img) in [(a, &pa, &p.imgs[0]), (b, &pb, &p.imgs[1])] {
            img.rx_page(q, &mut want);
            let got = pr.read(l.base + RX_VA + q * PAGE_SIZE, PAGE_SIZE as usize)?;
            ensure!(
                got == want,
                "{}: page {q} of the executable segment has the wrong bytes",
                l.tag
            );
        }
    }
    Ok(format!("{} sampled pages (ends, island borders, random) have exactly the generator's bytes in both processes", pages.len()))
}

fn check_pfn_identity(p: &Pair, a: &Live, b: &Live, visible: bool) -> R<String> {
    if !visible {
        skip!("pagemap does not reveal PFNs here (needs root with CAP_SYS_ADMIN)");
    }
    let n = p.plan.pages;
    let (pa, pb) = (a.proc()?, b.proc()?);
    let (va_a, va_b) = (a.base + RX_VA, b.base + RX_VA);
    pa.touch(va_a, n);
    pb.touch(va_b, n);
    let (ea, eb) = (pa.pagemap(va_a, n)?, pb.pagemap(va_b, n)?);
    let (mut same_common, mut same_diff, mut missing) = (0u64, 0u64, 0u64);
    for i in 0..n as usize {
        match (pfn_of(ea[i]), pfn_of(eb[i])) {
            (Some(x), Some(y)) => {
                if x == y {
                    if p.plan.is_diff(i as u64) {
                        same_diff += 1;
                    } else {
                        same_common += 1;
                    }
                }
            }
            _ => missing += 1,
        }
    }
    ensure!(missing == 0, "{missing} pages are not resident after being read");
    ensure!(same_diff == 0, "{same_diff} differing pages share a frame");
    ensure!(
        same_common == p.plan.common_pages(),
        "{same_common} of {} common pages share a frame",
        p.plan.common_pages()
    );
    Ok(format!(
        "{same_common}/{} common pages have the same PFN in both processes; 0/{} differing pages do",
        p.plan.common_pages(),
        p.plan.diff_pages
    ))
}

fn check_naive(
    env: &Env,
    p: &Pair,
    a: &Live,
    b: &Live,
    visible: bool,
    m: &mut Map<String, Value>,
) -> R<String> {
    let cap = account(&[a, b], visible)?;
    let t = Instant::now();
    let na = Live::spawn(
        env,
        &p.store,
        &p.manifest,
        &p.names[0],
        crate::proc::Conn::NoBroker,
        &["--mode", "naive"],
        LOAD_TIMEOUT,
    )?;
    let nb = Live::spawn(
        env,
        &p.store,
        &p.manifest,
        &p.names[1],
        crate::proc::Conn::NoBroker,
        &["--mode", "naive"],
        LOAD_TIMEOUT,
    )?;
    let naive_load = t.elapsed();
    let nv = account(&[&na, &nb], visible)?;
    m.insert(
        "physical".into(),
        json!({
            "capsr_distinct_pages": cap.distinct, "naive_distinct_pages": nv.distinct,
            "capsr_pss_kb": cap.pss_kb, "naive_pss_kb": nv.pss_kb, "naive_load_ms": naive_load.as_millis() as u64,
        }),
    );
    if let (Some(c), Some(n)) = (cap.distinct, nv.distinct) {
        ensure!(n > c, "capsr {c} distinct pages vs naive {n}: no saving");
        let saved = n - c;
        ensure!(
            saved * 10 >= p.plan.common_pages() * 9,
            "saved {saved} pages, but {} pages are common",
            p.plan.common_pages()
        );
        return Ok(format!(
            "distinct physical pages: capsr {c} ({}) vs naive {n} ({}); saved {saved} = {:.1}% of the {} common pages",
            mib(c * PAGE_SIZE),
            mib(n * PAGE_SIZE),
            100.0 * saved as f64 / p.plan.common_pages() as f64,
            p.plan.common_pages()
        ));
    }
    ensure!(
        cap.pss_kb < nv.pss_kb,
        "Pss capsr {} kB not below naive {} kB",
        cap.pss_kb,
        nv.pss_kb
    );
    Ok(format!(
        "PFNs hidden: Pss over both processes capsr {} kB vs naive {} kB",
        cap.pss_kb, nv.pss_kb
    ))
}

/// The main pair: pack, serve, load, account.
fn phase_main(env: &Env, o: &Opts, dir: &Path, report: &mut Report, sum: &mut Map<String, Value>) {
    let spec = Spec {
        size: o.size,
        overlap: o.overlap,
        islands: o.islands,
        seed: o.seed,
    };
    let pair = match build_pair(env, dir, &spec, "big") {
        Ok(p) => p,
        Err(e) => {
            report.add("bigbin.generate_pack", Status::Fail, e);
            return;
        }
    };
    let gen_s = pair.gen.as_secs_f64();
    let gen_bytes = pair.imgs[0].file_len() + pair.imgs[1].file_len();
    report.add(
        "bigbin.generate",
        Status::Pass,
        format!(
            "2 images of {} each streamed in {:.2} s ({:.0} MiB/s); {} pages, {} common ({:.1}% overlap), {} differing in {} islands",
            mib(pair.imgs[0].file_len()),
            gen_s,
            gen_bytes as f64 / 1048576.0 / gen_s.max(1e-9),
            pair.plan.pages,
            pair.plan.common_pages(),
            100.0 * pair.plan.overlap(),
            pair.plan.diff_pages,
            pair.plan.islands
        ),
    );
    sum.insert(
        "generate".into(),
        json!({"image_bytes": pair.imgs[0].file_len(), "pages": pair.plan.pages, "common_pages": pair.plan.common_pages(),
               "diff_pages": pair.plan.diff_pages, "islands": pair.plan.islands, "overlap": pair.plan.overlap(),
               "wall_ms": pair.gen.as_millis() as u64}),
    );
    report.record("bigbin.oracle", check_oracle(env, &pair));
    report.record("bigbin.pack", check_pack(&pair, sum));

    // ---- broker over the whole store
    let shmem0 = phys::meminfo_shmem_kb();
    let Some(broker) = broker_or_record(report, "bigbin.broker", env, &pair.store, "bigbin", &[]) else {
        return;
    };
    let shmem1 = phys::meminfo_shmem_kb();
    let shmem_delta = shmem0.zip(shmem1).map(|(a, b)| b.saturating_sub(a));
    report.add(
        "bigbin.broker",
        Status::Pass,
        format!(
            "store of {} verified, sealed and serving after {:.2} s; system Shmem grew by {}",
            mib(pair.packed.store_bytes),
            broker.ready_after.as_secs_f64(),
            shmem_delta.map_or("n/a".to_string(), |k| mib(k * 1024))
        ),
    );
    sum.insert(
        "broker".into(),
        json!({"ready_ms": broker.ready_after.as_millis() as u64, "shmem_delta_kib": shmem_delta}),
    );

    // ---- load both images
    let w = WORKLOAD.to_string();
    let extra = ["--verify", o.verify.as_str(), "--workload", w.as_str()];
    let conn = crate::proc::Conn::Socket(&broker.socket);
    let a = Live::spawn(
        env,
        &pair.store,
        &pair.manifest,
        &pair.names[0],
        conn,
        &extra,
        LOAD_TIMEOUT,
    );
    let b = Live::spawn(
        env,
        &pair.store,
        &pair.manifest,
        &pair.names[1],
        conn,
        &extra,
        LOAD_TIMEOUT,
    );
    let (a, b) = match (a, b) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => {
            let msg = [a.err(), b.err()]
                .into_iter()
                .flatten()
                .map(|s| match s {
                    crate::report::Stop::Fail(m) | crate::report::Stop::Skip(m) => m,
                })
                .collect::<Vec<_>>()
                .join("; ");
            report.add("bigbin.load", Status::Fail, msg);
            return;
        }
    };
    let r = (|| -> R<String> {
        let mut parts = Vec::new();
        for l in [&a, &b] {
            let fb = fallback_reasons(l.report());
            ensure!(fb.is_empty(), "{}: fallbacks {fb:?}", l.tag);
            ensure!(
                rep_u64(l.report(), "result")? == expected_result(WORKLOAD),
                "{}: result {} != {}",
                l.tag,
                rep_u64(l.report(), "result")?,
                expected_result(WORKLOAD)
            );
            let shared = rep_u64(l.report(), "shared_pages")?;
            ensure!(
                shared >= pair.plan.pages,
                "{}: shared_pages {shared} < {} executable pages",
                l.tag,
                pair.plan.pages
            );
            let n_vma = vmas(l)?;
            ensure!(n_vma <= 4096, "{}: {n_vma} VMAs exceed the default budget", l.tag);
            let (rss, shm) = phys::rss_status(l.pid())?;
            let span_kib = l.image.span / 1024;
            ensure!(
                shm * 2 < span_kib,
                "{}: RssShmem {shm} KiB right after load is not demand-paged (image {span_kib} KiB)",
                l.tag
            );
            parts.push(format!(
                "{}: load {} ms, {} extents mapped, {n_vma} VMAs, shared {shared} / private {} pages, RssShmem {} (of {})",
                l.tag,
                l.client.load_wall.as_millis(),
                rep_u64(l.report(), "mapped_extents").unwrap_or(0),
                rep_u64(l.report(), "private_pages").unwrap_or(0),
                mib(shm * 1024),
                mib(l.image.span)
            ));
            sum.insert(
                format!("load_{}", if l.tag.ends_with('a') { "a" } else { "b" }),
                json!({"wall_ms": l.client.load_wall.as_millis() as u64, "vmas": n_vma,
                       "mapped_extents": rep_u64(l.report(), "mapped_extents").unwrap_or(0),
                       "shared_pages": shared, "rss_shmem_kib_after_load": shm, "rss_kib_after_load": rss,
                       "timings_us": l.report().get("timings_us").cloned().unwrap_or(Value::Null)}),
            );
        }
        Ok(parts.join("; "))
    })();
    report.record("bigbin.load", r);
    report.record("bigbin.content", check_content(&pair, &a, &b));
    let visible = pfns_visible(&a).unwrap_or(false);
    report.record("bigbin.pfn_identity", check_pfn_identity(&pair, &a, &b, visible));
    if o.size <= o.naive_limit {
        let r = check_naive(env, &pair, &a, &b, visible, sum);
        report.record("bigbin.naive_compare", r);
    } else {
        report.add(
            "bigbin.naive_compare",
            Status::Skip,
            format!(
                "image size above --naive-limit ({}); naive mapping of both would cache {} of files",
                mib(o.naive_limit),
                mib(2 * o.size)
            ),
        );
    }
    drop((a, b));

    // ---- forced low budget on the same pair
    let low = o.low_budget.to_string();
    let r = (|| -> R<String> {
        let extra = [
            "--vma-budget",
            low.as_str(),
            "--verify",
            o.verify.as_str(),
            "--workload",
            w.as_str(),
        ];
        let l = Live::spawn(
            env,
            &pair.store,
            &pair.manifest,
            &pair.names[1],
            conn,
            &extra,
            LOAD_TIMEOUT,
        )?;
        let vb = fallbacks_of(l.report(), "vma_budget");
        ensure!(
            !vb.is_empty(),
            "no vma_budget fallback with budget {low}; got {:?}",
            fallback_reasons(l.report())
        );
        ensure!(
            rep_u64(l.report(), "shared_pages")? == 0,
            "shared_pages != 0 after the fallback"
        );
        ensure!(
            rep_u64(l.report(), "result")? == expected_result(WORKLOAD),
            "wrong result after the fallback"
        );
        let n = vmas(&l)?;
        sum.insert(
            "low_budget".into(),
            json!({"budget": o.low_budget, "vmas_after_fallback": n, "fallback": vb[0]}),
        );
        Ok(format!(
            "budget {low} on a {}-extent image: {} -> whole image private ({n} VMAs), result correct",
            pair.plan.expected_extents_b(),
            vb[0]
        ))
    })();
    report.record("bigbin.vma_budget_low", r);
}

/// The fragmented pair: more extents than the default budget allows.
fn phase_frag(env: &Env, o: &Opts, dir: &Path, report: &mut Report, sum: &mut Map<String, Value>) {
    let spec = Spec {
        size: o.frag_size,
        overlap: o.frag_overlap,
        islands: o.frag_islands,
        seed: o.seed ^ 0xf4a6,
    };
    let pair = match build_pair(env, dir, &spec, "frag") {
        Ok(p) => p,
        Err(e) => {
            report.add("bigbin.frag", Status::Fail, e);
            return;
        }
    };
    let eb = rx_extents(&pair.manifest, &pair.names[1]).unwrap_or(0);
    let Some(broker) = broker_or_record(report, "bigbin.frag.broker", env, &pair.store, "frag", &[]) else {
        return;
    };
    let conn = crate::proc::Conn::Socket(&broker.socket);
    let w = WORKLOAD.to_string();
    let verify = o.verify.as_str();
    let mut frag = Map::new();
    frag.insert("islands".into(), pair.plan.islands.into());
    frag.insert("extents_b".into(), eb.into());
    frag.insert(
        "pack_wall_ms".into(),
        (pair.packed.wall.as_millis() as u64).into(),
    );
    frag.insert("manifest_bytes".into(), pair.packed.manifest_bytes.into());

    // Default budget (4096): the fragmented image must fall back as a whole.
    let r = (|| -> R<String> {
        let a = Live::spawn(
            env,
            &pair.store,
            &pair.manifest,
            &pair.names[0],
            conn,
            &["--verify", verify, "--workload", &w],
            LOAD_TIMEOUT,
        )?;
        ensure!(
            fallback_reasons(a.report()).is_empty(),
            "the unfragmented image A fell back: {:?}",
            fallback_reasons(a.report())
        );
        let b = Live::spawn(
            env,
            &pair.store,
            &pair.manifest,
            &pair.names[1],
            conn,
            &["--verify", verify, "--workload", &w],
            LOAD_TIMEOUT,
        )?;
        ensure!(
            eb > 2048,
            "fragmented image has only {eb} extents; cannot exceed the default budget"
        );
        let vb = fallbacks_of(b.report(), "vma_budget");
        ensure!(
            !vb.is_empty(),
            "image B ({eb} extents) loaded without a vma_budget fallback: {:?}",
            fallback_reasons(b.report())
        );
        ensure!(
            rep_u64(b.report(), "shared_pages")? == 0,
            "B: shared_pages != 0 after the vma_budget fallback"
        );
        ensure!(
            rep_u64(b.report(), "result")? == expected_result(WORKLOAD),
            "B: wrong result after the fallback"
        );
        let (na, nb) = (vmas(&a)?, vmas(&b)?);
        frag.insert("default_budget".into(), json!({"fallback": vb[0], "vmas_b": nb, "vmas_a": na, "load_b_ms": b.client.load_wall.as_millis() as u64}));
        Ok(format!(
            "B has {eb} extents (needs about {} VMAs): {} -> private, {nb} VMAs, result correct; A (1 extent) shared with {na} VMAs",
            2 * eb,
            vb[0]
        ))
    })();
    report.record("bigbin.vma_budget_default", r);

    // Raised budget: the same image maps shared, and the real VMA cost is measured.
    let r = (|| -> R<String> {
        let budget = (4 * eb + 64).to_string();
        let b = Live::spawn(
            env,
            &pair.store,
            &pair.manifest,
            &pair.names[1],
            conn,
            &["--vma-budget", &budget, "--verify", verify, "--workload", &w],
            LOAD_TIMEOUT,
        )?;
        let fb = fallback_reasons(b.report());
        ensure!(fb.is_empty(), "with budget {budget}: fallbacks {fb:?}");
        ensure!(
            rep_u64(b.report(), "result")? == expected_result(WORKLOAD),
            "wrong result with {eb} shared extents"
        );
        let n = vmas(&b)?;
        ensure!(
            n >= eb && n <= 2 * eb + 64,
            "{n} VMAs for {eb} extents; expected between {eb} and {}",
            2 * eb + 64
        );
        frag.insert("raised_budget".into(), json!({"budget": budget.parse::<u64>().unwrap_or(0), "vmas_b": n, "load_ms": b.client.load_wall.as_millis() as u64,
            "shared_pages": rep_u64(b.report(), "shared_pages").unwrap_or(0)}));
        Ok(format!(
            "budget {budget}: all {eb} extents mapped shared in {} ms using {n} VMAs ({:.2} per extent), result correct",
            b.client.load_wall.as_millis(),
            n as f64 / eb as f64
        ))
    })();
    report.record("bigbin.vma_budget_raised", r);
    sum.insert("fragmented".into(), Value::Object(frag));
}

/// Runs the whole big-binary test inside `env.work`.
pub fn run(env: &Env, o: &Opts, report: &mut Report) {
    let dir = env.work.join("bigbin");
    let pages = o.size.div_ceil(PAGE_SIZE);
    let need =
        2 * o.size + (o.size as f64 * (1.0 + (1.0 - o.overlap))) as u64 + (o.frag_size * 7 / 2) + (64 << 20);
    match avail_bytes(&env.work) {
        Some(a) if a < need + need / 10 => {
            report.add(
                "bigbin",
                Status::Skip,
                format!(
                    "needs about {} of scratch space under {}, only {} available",
                    mib(need),
                    env.work.display(),
                    mib(a)
                ),
            );
            return;
        }
        _ => {}
    }
    let mut sum = Map::new();
    sum.insert("size_bytes".into(), o.size.into());
    sum.insert("pages".into(), pages.into());
    sum.insert("overlap_requested".into(), o.overlap.into());
    phase_main(env, o, &dir, report, &mut sum);
    // Free the big files before the fragmented pair is written.
    let _ = std::fs::remove_dir_all(&dir);
    phase_frag(env, o, &dir, report, &mut sum);
    let _ = std::fs::remove_dir_all(&dir);
    print_summary(&sum);
    report.metric("bigbin", Value::Object(sum));
}

fn print_summary(s: &Map<String, Value>) {
    let g = |p: &[&str]| -> Option<&Value> {
        let mut cur = s.get(p[0])?;
        for k in &p[1..] {
            cur = cur.get(k)?;
        }
        Some(cur)
    };
    let u = |p: &[&str]| g(p).and_then(Value::as_u64).unwrap_or(0);
    let f = |p: &[&str]| g(p).and_then(Value::as_f64).unwrap_or(0.0);
    println!("bigbin summary");
    println!(
        "  images        2 x {}  ({} pages, {:.1}% overlap, {} islands)",
        mib(u(&["generate", "image_bytes"])),
        u(&["generate", "pages"]),
        100.0 * f(&["generate", "overlap"]),
        u(&["generate", "islands"])
    );
    println!(
        "  pack          {} ms, peak RSS {} KiB, {} -> {} unique pages (ratio {:.3}), {} extents, manifest {} B, store {}",
        u(&["pack", "wall_ms"]),
        u(&["pack", "peak_rss_kib"]),
        u(&["pack", "total_pages"]),
        u(&["pack", "unique_pages"]),
        f(&["pack", "dedup_ratio"]),
        u(&["pack", "extents"]),
        u(&["pack", "manifest_bytes"]),
        mib(u(&["pack", "store_bytes"]))
    );
    println!("  broker        ready after {} ms", u(&["broker", "ready_ms"]));
    for k in ["load_a", "load_b"] {
        println!(
            "  {k}        {} ms, {} extents, {} VMAs, RssShmem after load {} KiB",
            u(&[k, "wall_ms"]),
            u(&[k, "mapped_extents"]),
            u(&[k, "vmas"]),
            u(&[k, "rss_shmem_kib_after_load"])
        );
    }
    if g(&["physical"]).is_some() {
        let pages = |k: &str| {
            g(&["physical", k])
                .and_then(Value::as_u64)
                .map_or_else(|| "n/a".to_string(), |v| format!("{v} distinct pages"))
        };
        println!(
            "  physical      capsr {} vs naive {} (Pss {} kB vs {} kB)",
            pages("capsr_distinct_pages"),
            pages("naive_distinct_pages"),
            u(&["physical", "capsr_pss_kb"]),
            u(&["physical", "naive_pss_kb"])
        );
    }
    if g(&["fragmented"]).is_some() {
        println!(
            "  fragmented    {} extents in B; default budget -> {}; raised budget -> {} VMAs",
            u(&["fragmented", "extents_b"]),
            g(&["fragmented", "default_budget", "fallback", "reason"])
                .map_or("no fallback".into(), ToString::to_string),
            u(&["fragmented", "raised_budget", "vmas_b"])
        );
    }
}
