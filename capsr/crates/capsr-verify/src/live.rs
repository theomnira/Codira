//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: A held loader process together with the manifest facts needed to inspect its memory, and physical-page accounting over several such processes.

use std::{path::Path, time::Duration};

use capsr_common::{
    consts::PAGE_SIZE,
    manifest::{Image, Manifest},
};
use serde_json::Value;

use crate::{
    env::Env,
    phys::{self, Proc},
    proc::{rep_base, run_args, Client, Conn},
    report::R,
};

/// A live `capsr-host run --hold` process.
pub struct Live {
    pub client: Client,
    pub base: u64,
    pub image: Image,
    pub tag: String,
}

impl Live {
    /// Spawns a held client for image `tag` and decodes its report.
    pub fn spawn(
        env: &Env,
        store: &Path,
        manifest: &Manifest,
        tag: &str,
        conn: Conn<'_>,
        extra: &[&str],
        timeout: Duration,
    ) -> R<Live> {
        let image = manifest
            .image(tag)
            .ok_or_else(|| format!("manifest has no image {tag:?}"))?
            .clone();
        let args = run_args(store, tag, conn, extra);
        let client = Client::spawn(env, &format!("live-{tag}"), &args, timeout)?;
        let base = rep_base(&client.report)?;
        Ok(Live {
            client,
            base,
            image,
            tag: tag.to_string(),
        })
    }

    /// Process id.
    pub fn pid(&self) -> u32 {
        self.client.pid
    }

    /// The client's JSON report.
    pub fn report(&self) -> &Value {
        &self.client.report
    }

    /// Opens pagemap and mem of the process.
    pub fn proc(&self) -> R<Proc> {
        Ok(Proc::open(self.pid())?)
    }

    /// `(first va, page count)` of the immutable core in this process.
    pub fn core(&self) -> R<(u64, u64)> {
        let c = self
            .image
            .core
            .as_ref()
            .ok_or_else(|| format!("image {} has no core range", self.tag))?;
        Ok((self.base + c.vaddr, c.size / PAGE_SIZE))
    }

    /// Address range `[base, base + span)` of the image reservation.
    pub fn range(&self) -> (u64, u64) {
        (self.base, self.base + self.image.span)
    }
}

/// Physical-memory totals over several processes.
pub struct Account {
    /// Distinct page frames across all processes (needs visible PFNs).
    pub distinct: Option<u64>,
    /// Resident readable pages summed per process (shared frames counted once per process).
    pub resident_pages: u64,
    /// Pss summed over each process's image range, in KiB.
    pub pss_kb: u64,
}

/// Faults in every readable page of each image range and counts the frames.
pub fn account(lives: &[&Live], pfns_visible: bool) -> R<Account> {
    let mut lists = Vec::new();
    let mut resident = 0u64;
    let mut pss = 0u64;
    for l in lives {
        let (a, b) = l.range();
        let p = l.proc()?;
        if pfns_visible {
            let v = p.resident_pfns(a, b)?;
            resident += v.len() as u64;
            lists.push(v);
        } else {
            for v in phys::maps(l.pid())? {
                if v.readable() && v.end > a && v.start < b {
                    p.touch(v.start.max(a), (v.end.min(b) - v.start.max(a)) / PAGE_SIZE);
                }
            }
        }
        pss += phys::pss_in(l.pid(), a, b)?;
    }
    Ok(Account {
        distinct: pfns_visible.then(|| phys::distinct_pfns(lists.iter())),
        resident_pages: resident,
        pss_kb: pss,
    })
}

/// Whether the kernel reveals PFNs to this process: the first shared page of
/// a live client (the core when there is one) must be present with a
/// non-zero frame number.
pub fn pfns_visible(l: &Live) -> R<bool> {
    let va = if let Ok((va, _)) = l.core() {
        va
    } else {
        let seg = l
            .image
            .segments
            .iter()
            .find(|s| !s.extents.is_empty())
            .ok_or("image has no shared segment")?;
        l.base + seg.vaddr
    };
    let p = l.proc()?;
    p.touch(va, 1);
    Ok(phys::pfn_of(p.pagemap(va, 1)?[0]).is_some())
}
