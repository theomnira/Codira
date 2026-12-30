//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Peak and current resident set size of the calling process from /proc/self/status (Linux).

/// Peak RSS (`VmHWM`) in KiB, if the kernel reports it.
pub fn peak_rss_kib() -> Option<u64> {
    status_field("VmHWM:")
}

/// Current RSS (`VmRSS`) in KiB.
pub fn current_rss_kib() -> Option<u64> {
    status_field("VmRSS:")
}

fn status_field(key: &str) -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|n| n.parse().ok())
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_rss() {
        let p = super::peak_rss_kib().unwrap();
        assert!(p > 0);
        assert!(super::current_rss_kib().unwrap() > 0);
    }
}
