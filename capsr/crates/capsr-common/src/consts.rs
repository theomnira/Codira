//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Format constants shared by the packer, broker, loader and verifier.

/// Size of a canonical page and of a store page (`x86_64` base page). An
/// ARM64 port with 16 KiB / 64 KiB kernels keeps 4 KiB store pages but must
/// map extents in multiples of the kernel page; see rt/README.md ("Porting").
pub const PAGE_SIZE: u64 = 4096;
/// `PAGE_SIZE` as `usize` for buffer sizing.
pub const PAGE_USIZE: usize = 4096;
/// `log2(PAGE_SIZE)`.
pub const PAGE_SHIFT: u32 = 12;
/// Leaves per Merkle node (one node covers 2 MiB).
pub const LEAVES_PER_NODE: u64 = 512;
/// Bytes covered by one Merkle node.
pub const NODE_SPAN: u64 = PAGE_SIZE * LEAVES_PER_NODE;
/// Streaming read block of the packer (one node span).
pub const READ_BLOCK: u64 = NODE_SPAN;

/// Merkle domain separation tags.
pub const DOMAIN_LEAF: u8 = 0x00;
pub const DOMAIN_NODE: u8 = 0x01;
pub const DOMAIN_ROOT: u8 = 0x02;
/// Domain tag of the manifest digest `BLAKE3(0x03 || manifest.json bytes)`.
pub const DOMAIN_MANIFEST: u8 = 0x03;

/// Store directory file names.
pub const MANIFEST_FILE: &str = "manifest.json";
pub const STORE_PAGES_FILE: &str = "store.pages";
pub const STORE_HASHES_FILE: &str = "store.hashes";

/// Manifest format identity.
pub const MANIFEST_FORMAT: &str = "capsr-manifest";
pub const MANIFEST_VERSION: u64 = 1;
pub const HASH_ALGORITHM: &str = "blake3-256";

/// Machine this build packs and loads for (x86-ism: the only place the
/// target `e_machine` is chosen).
#[cfg(target_arch = "x86_64")]
pub const TARGET_MACHINE: u16 = 62; // EM_X86_64
#[cfg(target_arch = "aarch64")]
pub const TARGET_MACHINE: u16 = 183; // EM_AARCH64
/// `arch` field of manifests written by this build.
#[cfg(target_arch = "x86_64")]
pub const ARCH_NAME: &str = "x86_64";
#[cfg(target_arch = "aarch64")]
pub const ARCH_NAME: &str = "aarch64";

/// Bytes per entry in store.hashes.
pub const HASH_LEN: usize = 32;

/// Exported entry symbol of every runtime image.
pub const ENTRY_SYMBOL: &str = "capsr_entry";
/// Section holding the immutable core; it must never carry a relocation.
pub const CORE_SECTION: &str = ".capsr_core";

/// Default per-image VMA budget of the loader.
pub const DEFAULT_VMA_BUDGET: u64 = 4096;

/// Parser limits (bounded work on hostile input).
pub const MAX_PHNUM: u16 = 1024;
pub const MAX_SHNUM: u16 = 16384;
pub const MAX_DYNAMIC_ENTRIES: u64 = 4096;
pub const MAX_NOTE_BYTES: u64 = 1 << 20;
pub const MAX_SYMBOL_NAME: usize = 4096;
pub const MAX_HASH_CHAIN_STEPS: u64 = 1 << 22;
