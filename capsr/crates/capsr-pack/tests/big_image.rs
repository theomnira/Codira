//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Large-image streaming test for capsr-pack: packs two multi-hundred-MiB images that share a large read-only segment and checks that peak RSS stays far below the input size.
//!
//! Ignored by default (it writes large temporary files). Run with:
//! `CAPSR_WORK=/path/with/space cargo test -p capsr-pack --release --test big_image -- --ignored --nocapture`
//! `CAPSR_BIG_MIB` sets the size of the shared segment per image (default 512).

use std::{fs, path::PathBuf, process::Command};

use capsr_common::{
    elf::{PF_R, PF_W, PF_X},
    elfbuild::{ElfBuilder, SegSpec},
};

#[test]
#[ignore = "writes large temporary files; run explicitly"]
fn big_images_stream_in_bounded_memory() {
    let mib: u64 = std::env::var("CAPSR_BIG_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512);
    let work = PathBuf::from(
        std::env::var("CAPSR_WORK").unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
    )
    .join(format!("capsr-pack-big-{}", std::process::id()));
    fs::create_dir_all(&work).unwrap();
    let big = mib << 20;
    let mut paths = Vec::new();
    for (i, name) in ["big_a", "big_b"].iter().enumerate() {
        let shim_va = 0x1000 + big;
        let mut b = ElfBuilder::new();
        b.segment(SegSpec::pattern(0x1000, PF_R | PF_X, big, 0xc0de, u64::MAX))
            .segment(SegSpec::pattern(shim_va, PF_R | PF_X, 0x4000, 100 + i as u64, 4))
            .segment(SegSpec::new(shim_va + 0x4000, PF_R | PF_W, vec![0; 64]).memsz(0x1000))
            .reloc_relative(shim_va + 0x4000, shim_va as i64)
            .symbol("capsr_entry", shim_va)
            .build_id(&[i as u8 + 1; 20])
            .section(".capsr_core", 0x1000, big);
        let p = work.join(format!("{name}.so"));
        b.write_to(&p).unwrap();
        paths.push(p);
    }
    let out = work.join("store");
    let o = Command::new(env!("CARGO_BIN_EXE_capsr-pack"))
        .arg("--out")
        .arg(&out)
        .arg("--image")
        .arg(format!("a={}", paths[0].display()))
        .arg("--image")
        .arg(format!("b={}", paths[1].display()))
        .arg("--json")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    let _ = fs::remove_dir_all(&work);
    assert!(
        o.status.success(),
        "capsr-pack failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let rss = v["peak_rss_kib"].as_u64().unwrap();
    let input_kib = 2 * big / 1024;
    println!(
        "big image pack: input {} MiB, total_pages {}, unique_pages {}, dedup_ratio {:.3}, extents {}, manifest_bytes {}, peak_rss_kib {}, elapsed_ms {}",
        2 * mib,
        v["total_pages"], v["unique_pages"], v["dedup_ratio"].as_f64().unwrap(), v["extents"], v["manifest_bytes"], rss, v["elapsed_ms"]
    );
    assert!(
        rss < input_kib / 8,
        "peak RSS {rss} KiB is not bounded (input {input_kib} KiB)"
    );
    assert!(v["extents"].as_u64().unwrap() <= 16, "extents must be coalesced");
}
